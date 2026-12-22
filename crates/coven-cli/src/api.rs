mod owner_outcome_unknown;
mod proposal_apply_intent;
mod proposal_decision_origin;
mod proposal_document;
mod proposal_preflight;
mod proposal_revision;
mod window_recovery;
#[cfg(test)]
use crate::proposal_store::read_scheduler_cursor;
use crate::proposal_store::{scheduler_candidate_batch, write_scheduler_cursor};
use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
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

fn vacuum_store(coven_home: &Path, pool: Option<&store::pool::StorePool>) -> Result<ApiResponse> {
    if let Some(pool) = pool {
        pool.clear();
    }
    let store_path = store_path(coven_home);
    match store::vacuum_store_path(&store_path) {
        Ok(report) => json_response(
            200,
            &json!({
                "ok": true,
                "eventIndexRebuilt": report.event_index_rebuilt,
                "integrityCheck": report.integrity_check,
            }),
        ),
        Err(error) => api_error(
            500,
            "store_vacuum_failed",
            "Failed to vacuum Coven store.",
            Some(json!({
                "storePath": store_path.display().to_string(),
                "error": error.to_string(),
            })),
        ),
    }
}

fn generate_travel_profile(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let Some(familiar_id) = payload.get("familiarId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "familiarId is required.", None);
    };
    if familiar_id.trim().is_empty() {
        return api_error(400, "invalid_request", "familiarId is required.", None);
    }
    let workspace_id = payload
        .get("workspaceId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("default");
    let expires_in_seconds = payload
        .get("expiresInSeconds")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(7 * 24 * 60 * 60);
    let stale_after_seconds = payload
        .get("staleAfterSeconds")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(2 * 24 * 60 * 60)
        .min(expires_in_seconds);

    let conn = store::open_store(&store_path(coven_home))?;
    let source_hub_id = store::get_or_insert_store_meta(
        &conn,
        "travel_source_hub_id",
        &format!("hub_{}", Uuid::new_v4()),
    )?;

    let now = UtcTime::now();
    let generated_at = now.nanos_z();
    let expires_at = (now + jiff::SignedDuration::from_secs(expires_in_seconds)).nanos_z();
    let stale_after = (now + jiff::SignedDuration::from_secs(stale_after_seconds)).nanos_z();
    let profile_id = format!("travel_{}", Uuid::new_v4());
    let source_revision = json!({
        "memoryRevision": format!("mem_{}", Uuid::new_v4()),
        "loopRevision": format!("loop_{}", Uuid::new_v4()),
    });
    let permissions = json!({
        "mode": "travel-read-only",
        "allowedLocalAgents": ["lightweight"],
        "allowMemoryOverwrite": false,
        "allowHeavyweightLocalWork": false,
    });
    let scope = json!({
        "familiarId": familiar_id,
        "workspaceId": workspace_id,
    });
    let source_hub = json!({
        "hubId": source_hub_id,
        "displayName": "Coven hub",
    });
    let memory_context: Vec<_> = crate::cockpit_sources::scan_memory(coven_home)?
        .into_iter()
        .filter(|memory| memory.familiar_id == familiar_id)
        .collect();
    let profile_payload = json!({
        "version": "0.1",
        "profileId": profile_id,
        "generatedAt": generated_at,
        "expiresAt": expires_at,
        "staleAfter": stale_after,
        "sourceHub": source_hub,
        "scope": scope,
        "sourceRevision": source_revision,
        "permissions": permissions,
        "payload": {
            "memoryContext": memory_context,
            "workspaceContext": [],
            "policyContext": [],
        },
    });
    let profile_bytes =
        serde_json::to_vec(&profile_payload).context("failed to serialize travel profile")?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&profile_bytes)
        .context("failed to compress travel profile")?;
    let compressed = encoder
        .finish()
        .context("failed to finish travel profile")?;
    let profile_blob = base64::engine::general_purpose::STANDARD.encode(&compressed);
    let mut hasher = Sha256::new();
    hasher.update(&compressed);
    let digest = hasher.finalize();
    let hex_digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let content_hash = format!("sha256:{hex_digest}");
    let profile_dir = coven_home.join("travel").join("profiles");
    std::fs::create_dir_all(&profile_dir)
        .with_context(|| format!("failed to create {}", profile_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to protect {}", profile_dir.display()))?;
    }
    let profile_path = profile_dir.join(format!("{profile_id}.json.gz"));
    std::fs::write(&profile_path, &compressed)
        .with_context(|| format!("failed to write {}", profile_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to protect {}", profile_path.display()))?;
    }
    let mut file_permissions = std::fs::metadata(&profile_path)
        .with_context(|| format!("failed to inspect {}", profile_path.display()))?
        .permissions();
    file_permissions.set_readonly(true);
    std::fs::set_permissions(&profile_path, file_permissions)
        .with_context(|| format!("failed to mark {} read-only", profile_path.display()))?;

    store::insert_travel_profile(
        &conn,
        &store::TravelProfileRecord {
            id: profile_id.clone(),
            familiar_id: familiar_id.to_string(),
            workspace_id: workspace_id.to_string(),
            version: "0.1".to_string(),
            generated_at: generated_at.clone(),
            expires_at: expires_at.clone(),
            stale_after: stale_after.clone(),
            source_hub_id: source_hub_id.clone(),
            source_revision_json: source_revision.to_string(),
            permissions_json: permissions.to_string(),
            payload_json: profile_payload["payload"].to_string(),
            encoding: "gzip+base64".to_string(),
            content_hash: content_hash.clone(),
            profile_blob: profile_blob.clone(),
            created_at: generated_at.clone(),
        },
    )?;

    json_response(
        201,
        &json!({
            "profileId": profile_id,
            "version": "0.1",
            "generatedAt": generated_at,
            "expiresAt": expires_at,
            "staleAfter": stale_after,
            "sourceHub": source_hub,
            "scope": scope,
            "sourceRevision": source_revision,
            "permissions": permissions,
            "encoding": "gzip+base64",
            "contentHash": content_hash,
            "profileBlob": profile_blob,
        }),
    )
}

fn upload_travel_delta(coven_home: &Path, body: Option<&str>, query: &str) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let Some(profile_id) = payload.get("profileId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "profileId is required.", None);
    };
    let Some(source_hub_id) = payload.get("sourceHubId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "sourceHubId is required.", None);
    };
    let Some(client_id) = payload.get("clientId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "clientId is required.", None);
    };

    let conn = store::open_store(&store_path(coven_home))?;
    let Some(profile) = store::get_travel_profile(&conn, profile_id)? else {
        return api_error(
            404,
            "travel_profile_not_found",
            "Travel profile was not found.",
            Some(json!({ "profileId": profile_id })),
        );
    };
    if profile.source_hub_id != source_hub_id {
        return api_error(
            409,
            "source_hub_mismatch",
            "Offline delta source hub does not match the travel profile.",
            Some(json!({
                "profileId": profile_id,
                "expectedSourceHubId": profile.source_hub_id,
                "sourceHubId": source_hub_id,
            })),
        );
    }
    if profile_freshness(&profile) == "expired" {
        return api_error(
            409,
            "travel_profile_expired",
            "Travel profile has expired and cannot accept offline deltas.",
            Some(json!({
                "profileId": profile_id,
                "expiresAt": profile.expires_at,
            })),
        );
    }

    let accepted_events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(|events| events.len() as i64)
        .unwrap_or(0);
    let accepted_artifacts = payload
        .get("artifacts")
        .and_then(Value::as_array)
        .map(|artifacts| artifacts.len() as i64)
        .unwrap_or(0);
    let memory_review_state = if payload
        .get("proposedMemoryAdditions")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        "queued"
    } else {
        "none"
    };
    let state = match query_param(query, "state") {
        Some("handoff_pending") => "handoff_pending",
        Some("syncing_delta") => "syncing_delta",
        Some("hub_resumed") => "hub_resumed",
        Some(other) => {
            return api_error(
                400,
                "invalid_request",
                "travel delta state must be `handoff_pending`, `syncing_delta`, or `hub_resumed`.",
                Some(json!({ "state": other })),
            );
        }
        None if query_param(query, "defer") == Some("1") => "handoff_pending",
        None => "hub_resumed",
    };
    let now = current_timestamp();
    let delta_id = format!("delta_{}", Uuid::new_v4());
    let reconciliation_session_id = format!("travel-{delta_id}");
    store::insert_session(
        &conn,
        &store::SessionRecord {
            id: reconciliation_session_id.clone(),
            project_root: coven_home.to_string_lossy().into_owned(),
            harness: "travel".to_string(),
            title: format!("Travel delta from {client_id}"),
            status: "completed".to_string(),
            exit_code: Some(0),
            archived_at: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            conversation_id: Some(client_id.to_string()),
            familiar_id: Some(profile.familiar_id.clone()),
            execution_binding: None,
            labels: vec!["travel".to_string(), "offline-delta".to_string()],
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        },
    )?;
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        for event in events {
            insert_event(
                &conn,
                coven_home,
                &reconciliation_session_id,
                "travel.offline_event",
                event.clone(),
            )?;
        }
    }
    if let Some(artifacts) = payload.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            insert_event(
                &conn,
                coven_home,
                &reconciliation_session_id,
                "travel.offline_artifact",
                artifact.clone(),
            )?;
        }
    }
    store::insert_travel_delta(
        &conn,
        &store::TravelDeltaRecord {
            id: delta_id.clone(),
            profile_id: profile_id.to_string(),
            source_hub_id: source_hub_id.to_string(),
            client_id: client_id.to_string(),
            state: state.to_string(),
            raw_delta_json: payload.to_string(),
            accepted_events,
            accepted_artifacts,
            memory_review_state: memory_review_state.to_string(),
            canonical_memory_overwrite_applied: false,
            created_at: now.clone(),
            updated_at: now,
        },
    )?;

    json_response(
        202,
        &json!({
            "deltaId": delta_id,
            "state": state,
            "acceptedEvents": accepted_events,
            "acceptedArtifacts": accepted_artifacts,
            "memoryReviewState": memory_review_state,
            "canonicalMemoryOverwriteApplied": false,
            "reconciliationSessionId": reconciliation_session_id,
            "hubRevision": {
                "memoryRevision": format!("mem_{}", Uuid::new_v4()),
                "loopRevision": format!("loop_{}", Uuid::new_v4()),
            },
        }),
    )
}

fn travel_state(
    coven_home: &Path,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let Some(client_id) = query_param(query, "clientId") else {
        return api_error(
            400,
            "invalid_request",
            "clientId query parameter is required.",
            None,
        );
    };
    with_read_store(pool, coven_home, |conn| {
        let latest = store::latest_travel_delta_for_client(conn, client_id)?;
        let requested_profile = match query_param(query, "profileId") {
            Some(profile_id) => match store::get_travel_profile(conn, profile_id)? {
                Some(profile) => Some(profile),
                None => {
                    return api_error(
                        404,
                        "travel_profile_not_found",
                        "Travel profile was not found.",
                        Some(json!({ "profileId": profile_id })),
                    );
                }
            },
            None => None,
        };
        let valid_states = [
            "hub_active",
            "travel_local",
            "travel_stale",
            "handoff_pending",
            "syncing_delta",
            "hub_resumed",
        ];
        match latest {
            Some(delta) => {
                let profile = match store::get_travel_profile(conn, &delta.profile_id)? {
                    Some(profile) => Some(profile),
                    None => requested_profile,
                };
                let freshness = profile.as_ref().map(profile_freshness).unwrap_or("unknown");
                let pending_delta_bytes =
                    if delta.state == "handoff_pending" || delta.state == "syncing_delta" {
                        delta.raw_delta_json.len()
                    } else {
                        0
                    };
                json_response(
                    200,
                    &json!({
                        "state": delta.state,
                        "profileId": delta.profile_id,
                        "pendingDeltaBytes": pending_delta_bytes,
                        "lastSyncError": null,
                        "hubReachable": true,
                        "profileFreshness": freshness,
                        "travelExecutionAllowed": freshness != "expired",
                        "validStates": valid_states,
                    }),
                )
            }
            None => {
                if let Some(profile) = requested_profile {
                    let freshness = profile_freshness(&profile);
                    let state = match freshness {
                        "fresh" => "travel_local",
                        "stale" | "expired" => "travel_stale",
                        _ => "travel_local",
                    };
                    json_response(
                        200,
                        &json!({
                            "state": state,
                            "profileId": profile.id,
                            "pendingDeltaBytes": 0,
                            "lastSyncError": null,
                            "hubReachable": false,
                            "profileFreshness": freshness,
                            "travelExecutionAllowed": freshness != "expired",
                            "validStates": valid_states,
                        }),
                    )
                } else {
                    json_response(
                        200,
                        &json!({
                            "state": "hub_active",
                            "profileId": null,
                            "pendingDeltaBytes": 0,
                            "lastSyncError": null,
                            "hubReachable": true,
                            "profileFreshness": "none",
                            "travelExecutionAllowed": true,
                            "validStates": valid_states,
                        }),
                    )
                }
            }
        }
    })
}

fn profile_freshness(profile: &store::TravelProfileRecord) -> &'static str {
    if timestamp_is_past_or_now(&profile.expires_at) {
        "expired"
    } else if timestamp_is_past_or_now(&profile.stale_after) {
        "stale"
    } else {
        "fresh"
    }
}

fn timestamp_is_past_or_now(timestamp: &str) -> bool {
    crate::timestamp::parse_rfc3339(timestamp)
        .map(|dt| dt <= UtcTime::now())
        .unwrap_or(true)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerDecisionRequest {
    job_id: String,
    #[serde(default)]
    required_capabilities: Vec<String>,
    #[serde(default)]
    task_weight: Option<String>,
    #[serde(default)]
    travel_state: Option<String>,
    #[serde(default)]
    allow_heavyweight_local_work: bool,
    #[serde(default)]
    nodes: Vec<SchedulerNodeInput>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerNodeInput {
    node_id: String,
    role: String,
    #[serde(default)]
    available: bool,
    #[serde(default)]
    capabilities: Vec<String>,
    #[serde(default)]
    queue_pressure: i64,
    #[serde(default)]
    battery_percent: Option<i64>,
    #[serde(default)]
    power_source: Option<String>,
    #[serde(default)]
    queued_job_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SchedulerRedispatchRequest {
    loop_id: String,
    job_id: String,
    current_node_id: String,
    #[serde(default)]
    required_capabilities: Vec<String>,
    #[serde(default)]
    loop_resumable: bool,
    #[serde(default)]
    nodes: Vec<SchedulerNodeInput>,
}

/// Load scheduler candidates from the persistent hub node registry (#301).
/// Used when a scheduler request omits its `nodes` snapshot, so ad-hoc
/// snapshots and hub-registered nodes share one source of truth. Subqueue
/// contents come from the persistent per-executor queues.
fn scheduler_nodes_from_registry(conn: &rusqlite::Connection) -> Result<Vec<SchedulerNodeInput>> {
    let queued_by_node: std::collections::HashMap<String, Vec<String>> =
        store::list_executor_queues(conn)?
            .into_iter()
            .map(|queue| {
                let job_ids: Vec<String> =
                    serde_json::from_str(&queue.job_ids_json).unwrap_or_default();
                (queue.node_id, job_ids)
            })
            .collect();
    Ok(store::list_nodes(conn)?
        .into_iter()
        .map(|node| {
            let capabilities: Vec<String> =
                serde_json::from_str(&node.capabilities_json).unwrap_or_default();
            SchedulerNodeInput {
                queued_job_ids: queued_by_node
                    .get(&node.node_id)
                    .cloned()
                    .unwrap_or_default(),
                node_id: node.node_id,
                role: node.role,
                available: node.available,
                capabilities,
                queue_pressure: node.queue_pressure,
                battery_percent: None,
                power_source: None,
            }
        })
        .collect())
}

fn scheduler_decision(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let mut request: SchedulerDecisionRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if request.job_id.trim().is_empty() {
        return api_error(400, "invalid_request", "jobId is required.", None);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let nodes_source = if request.nodes.is_empty() {
        request.nodes = scheduler_nodes_from_registry(&conn)?;
        "hub_registry"
    } else {
        "request_snapshot"
    };
    if request.nodes.is_empty() {
        return api_error(
            409,
            "no_scheduler_target",
            "No scheduler nodes were supplied and the hub node registry is empty.",
            Some(json!({ "jobId": request.job_id, "nodesSource": nodes_source })),
        );
    }

    let heavy_travel_local = request.task_weight.as_deref() == Some("heavyweight")
        && matches!(
            request.travel_state.as_deref(),
            Some("travel_local") | Some("travel_stale")
        )
        && !request.allow_heavyweight_local_work;
    let battery_blocked_any = request.nodes.iter().any(|node| {
        node.available
            && node_supports_capabilities(node, &request.required_capabilities)
            && travel_battery_blocks_laptop_local(node, request.travel_state.as_deref())
    });
    let mut candidates: Vec<&SchedulerNodeInput> = request
        .nodes
        .iter()
        .filter(|node| node.available)
        .filter(|node| node_supports_capabilities(node, &request.required_capabilities))
        .filter(|node| !(heavy_travel_local && node.role == "laptop_local"))
        .filter(|node| !travel_battery_blocks_laptop_local(node, request.travel_state.as_deref()))
        .collect();
    candidates.sort_by(|left, right| {
        left.queue_pressure
            .cmp(&right.queue_pressure)
            .then_with(|| scheduler_role_rank(&left.role).cmp(&scheduler_role_rank(&right.role)))
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    let Some(target_node) = candidates.first().copied() else {
        return api_error(
            409,
            "no_scheduler_target",
            "No available scheduler node matches the requested capabilities and policy.",
            Some(json!({
                "jobId": request.job_id,
                "requiredCapabilities": request.required_capabilities,
                "travelState": request.travel_state.unwrap_or_else(|| "hub_active".to_string()),
                "batteryAware": battery_blocked_any,
            })),
        );
    };

    let decision_id = format!("sched_{}", Uuid::new_v4());
    let target = json!({
        "role": target_node.role,
        "nodeId": target_node.node_id,
    });
    let travel_state = request
        .travel_state
        .clone()
        .unwrap_or_else(|| "hub_active".to_string());
    let inputs = json!({
        "requiredCapabilities": request.required_capabilities,
        "queuePressure": queue_pressure_label(target_node.queue_pressure),
        "travelState": travel_state,
        "taskWeight": request.task_weight.unwrap_or_else(|| "normal".to_string()),
        "nodesSource": nodes_source,
    });
    let reason = format!(
        "{} has required capability set and {} queue pressure",
        target_node.role,
        queue_pressure_label(target_node.queue_pressure)
    );
    let now = current_timestamp();
    let record = store::SchedulerDecisionRecord {
        id: decision_id,
        job_id: request.job_id,
        target_role: target_node.role.clone(),
        target_node_id: Some(target_node.node_id.clone()),
        target_json: target.to_string(),
        reason,
        inputs_json: inputs.to_string(),
        created_at: now,
    };
    store::insert_scheduler_decision(&conn, &record)?;
    let response = scheduler_decision_response(&record)?;
    json_response(201, &response)
}

fn get_scheduler_decision(
    coven_home: &Path,
    decision_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    with_read_store(
        pool,
        coven_home,
        |conn| match store::get_scheduler_decision(conn, decision_id)? {
            Some(record) => json_response(200, &scheduler_decision_response(&record)?),
            None => api_error(
                404,
                "scheduler_decision_not_found",
                "Scheduler decision was not found.",
                Some(json!({ "decisionId": decision_id })),
            ),
        },
    )
}

fn scheduler_redispatch(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let mut request: SchedulerRedispatchRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if request.loop_id.trim().is_empty() {
        return api_error(400, "invalid_request", "loopId is required.", None);
    }
    if request.job_id.trim().is_empty() {
        return api_error(400, "invalid_request", "jobId is required.", None);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let nodes_source = if request.nodes.is_empty() {
        request.nodes = scheduler_nodes_from_registry(&conn)?;
        "hub_registry"
    } else {
        "request_snapshot"
    };
    let Some(current_node) = request
        .nodes
        .iter()
        .find(|node| node.node_id == request.current_node_id)
    else {
        return api_error(
            400,
            "invalid_request",
            if nodes_source == "hub_registry" {
                "currentNodeId must refer to a node in the hub registry."
            } else {
                "currentNodeId must refer to a supplied node."
            },
            Some(json!({
                "currentNodeId": request.current_node_id,
                "nodesSource": nodes_source,
            })),
        );
    };
    let preserved_job_ids = if current_node.queued_job_ids.is_empty() {
        vec![request.job_id.clone()]
    } else {
        current_node.queued_job_ids.clone()
    };
    let node_availability: Vec<Value> = request
        .nodes
        .iter()
        .map(|node| {
            json!({
                "nodeId": node.node_id,
                "role": node.role,
                "available": node.available,
                "queuePressure": queue_pressure_label(node.queue_pressure),
            })
        })
        .collect();
    let mut candidates: Vec<&SchedulerNodeInput> = request
        .nodes
        .iter()
        .filter(|node| node.node_id != request.current_node_id)
        .filter(|node| node.available)
        .filter(|node| node_supports_capabilities(node, &request.required_capabilities))
        .collect();
    candidates.sort_by(|left, right| {
        left.queue_pressure
            .cmp(&right.queue_pressure)
            .then_with(|| scheduler_role_rank(&left.role).cmp(&scheduler_role_rank(&right.role)))
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    let target_node = candidates
        .first()
        .copied()
        .filter(|_| request.loop_resumable);
    let (state, target, reason) = match target_node {
        Some(node) => (
            "redispatched",
            json!({
                "role": node.role,
                "nodeId": node.node_id,
            }),
            format!(
                "{} went offline; redispatched resumable loop to {}",
                request.current_node_id, node.node_id
            ),
        ),
        None => (
            "paused",
            json!({
                "role": "paused",
                "nodeId": null,
            }),
            format!(
                "{} went offline; preserved subqueue and paused loop",
                request.current_node_id
            ),
        ),
    };
    let inputs = json!({
        "requiredCapabilities": request.required_capabilities,
        "failedNodeId": request.current_node_id,
        "loopResumable": request.loop_resumable,
        "nodeAvailability": node_availability,
        "nodesSource": nodes_source,
    });
    let now = current_timestamp();
    let decision_id = format!("sched_{}", Uuid::new_v4());
    let record = store::SchedulerDecisionRecord {
        id: decision_id.clone(),
        job_id: request.job_id.clone(),
        target_role: target["role"].as_str().unwrap_or("unknown").to_string(),
        target_node_id: target["nodeId"].as_str().map(str::to_string),
        target_json: target.to_string(),
        reason: reason.clone(),
        inputs_json: inputs.to_string(),
        created_at: now.clone(),
    };
    store::insert_scheduler_decision(&conn, &record)?;
    let preserved_job_ids_json =
        serde_json::to_string(&preserved_job_ids).context("failed to serialize preserved queue")?;
    store::upsert_executor_queue(
        &conn,
        &store::ExecutorQueueRecord {
            node_id: request.current_node_id.clone(),
            job_ids_json: preserved_job_ids_json,
            updated_at: now.clone(),
        },
    )?;
    let node_availability_json = serde_json::to_string(&node_availability)
        .context("failed to serialize node availability")?;
    store::upsert_scheduler_loop_state(
        &conn,
        &store::SchedulerLoopStateRecord {
            loop_id: request.loop_id.clone(),
            job_id: request.job_id.clone(),
            state: state.to_string(),
            decision_id: decision_id.clone(),
            target_json: target.to_string(),
            preserved_subqueue_node_id: request.current_node_id.clone(),
            node_availability_json,
            reason: reason.clone(),
            created_at: now.clone(),
            updated_at: now.clone(),
        },
    )?;
    // When the job is tracked in the hub's persistent global queue, keep the
    // hub job, routing table, and executor subqueues consistent with this
    // redispatch decision (#301).
    let hub_job_synced = crate::hub::apply_redispatch_outcome(
        &conn,
        &request.job_id,
        target["nodeId"].as_str(),
        &decision_id,
        &reason,
        &now,
    )?;
    json_response(
        202,
        &json!({
            "decisionId": decision_id,
            "state": state,
            "loopId": request.loop_id,
            "jobId": request.job_id,
            "target": target,
            "reason": reason,
            "preservedSubqueue": {
                "nodeId": request.current_node_id,
                "jobIds": preserved_job_ids,
            },
            "nodeAvailability": node_availability,
            "hubJobSynced": hub_job_synced,
            "createdAt": now,
        }),
    )
}

fn get_scheduler_loop_state(
    coven_home: &Path,
    loop_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let (record, queue) = with_read_store(pool, coven_home, |conn| {
        let Some(record) = store::get_scheduler_loop_state(conn, loop_id)? else {
            return Ok((None, None));
        };
        let queue = store::get_executor_queue(conn, &record.preserved_subqueue_node_id)?;
        Ok((Some(record), queue))
    })?;
    let Some(record) = record else {
        return api_error(
            404,
            "scheduler_loop_not_found",
            "Scheduler loop state was not found.",
            Some(json!({ "loopId": loop_id })),
        );
    };
    let target: Value =
        serde_json::from_str(&record.target_json).context("failed to parse scheduler target")?;
    let node_availability: Value = serde_json::from_str(&record.node_availability_json)
        .context("failed to parse scheduler node availability")?;
    let job_ids: Value = match queue {
        Some(queue) => serde_json::from_str(&queue.job_ids_json)
            .context("failed to parse executor queue job ids")?,
        None => json!([]),
    };
    json_response(
        200,
        &json!({
            "decisionId": record.decision_id,
            "state": record.state,
            "loopId": record.loop_id,
            "jobId": record.job_id,
            "target": target,
            "reason": record.reason,
            "preservedSubqueue": {
                "nodeId": record.preserved_subqueue_node_id,
                "jobIds": job_ids,
            },
            "nodeAvailability": node_availability,
            "createdAt": record.created_at,
            "updatedAt": record.updated_at,
        }),
    )
}

fn scheduler_decision_response(record: &store::SchedulerDecisionRecord) -> Result<Value> {
    let target: Value =
        serde_json::from_str(&record.target_json).context("failed to parse scheduler target")?;
    let inputs: Value =
        serde_json::from_str(&record.inputs_json).context("failed to parse scheduler inputs")?;
    Ok(json!({
        "decisionId": record.id,
        "jobId": record.job_id,
        "target": target,
        "reason": record.reason,
        "inputs": inputs,
        "createdAt": record.created_at,
    }))
}

fn scheduler_role_rank(role: &str) -> i32 {
    match role {
        "compute_executor" => 0,
        "stationary_executor" => 1,
        "hub" => 2,
        "laptop_local" => 3,
        _ => 4,
    }
}

fn node_supports_capabilities(node: &SchedulerNodeInput, required_capabilities: &[String]) -> bool {
    required_capabilities.iter().all(|required| {
        node.capabilities
            .iter()
            .any(|capability| capability == required)
    })
}

fn travel_battery_blocks_laptop_local(
    node: &SchedulerNodeInput,
    travel_state: Option<&str>,
) -> bool {
    if node.role != "laptop_local" {
        return false;
    }
    if !matches!(travel_state, Some("travel_local") | Some("travel_stale")) {
        return false;
    }
    if node.power_source.as_deref() != Some("battery") {
        return false;
    }
    node.battery_percent.is_some_and(|percent| percent <= 15)
}

fn queue_pressure_label(queue_pressure: i64) -> &'static str {
    match queue_pressure {
        i64::MIN..=2 => "low",
        3..=6 => "medium",
        _ => "high",
    }
}

pub(crate) fn launch_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    launch_session_with_executor(
        coven_home,
        body,
        authority,
        runtime.registration_writer(),
        &mut |launch, writer| match writer {
            Some(writer) => runtime.launch_session_with_writer(launch, writer),
            None => runtime.launch_session(launch),
        },
    )
}

pub(crate) fn launch_session_with_executor(
    coven_home: &Path,
    body: Option<&str>,
    authority: RequestAuthority,
    registration: Option<&store::registration::RegistrationWriter>,
    execute: &mut dyn FnMut(
        &SessionLaunch,
        Option<crate::maintenance_gate::WriterLease>,
    ) -> Result<()>,
) -> Result<ApiResponse> {
    // Client-side validation errors (malformed JSON, bad fields,
    // unsupported launchMode, malformed `conversation` object, …) must
    // become structured 400 responses. Bubbling them up as Err crashes
    // the daemon, since the api-server loop `?`-propagates errors out
    // of the accept loop and terminates the process.
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if payload.get("sessionPolicy").is_some() {
        return api_error(
            400,
            "invalid_request",
            "sessionPolicy is not accepted on legacy launch; use /api/v1/sessions/restricted.",
            None,
        );
    }
    if let Some(value) = payload.get("executionBinding") {
        let binding = match crate::execution_binding::parse(value) {
            Ok(binding) => binding,
            Err(error) => return execution_binding_error(error),
        };
        let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
        if let Err(field) = validate_binding_relationship(&binding, raw_caller_familiar_id) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": [field] })),
            );
        }
        let raw_familiar_id = raw_top_level_familiar_id(&payload);
        if raw_familiar_id.is_none_or(|value| value.is_empty() || value.trim() != value) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        }
        if raw_familiar_id != Some(binding.familiar_id.as_str()) {
            return execution_binding_mismatch("executionBinding.familiarId");
        }
        if payload.get("requestAdoption").is_some() {
            return request_adoption_invalid("requestAdoption");
        }
        return request_adoption_required();
    }
    if payload.get("requestAdoption").is_some() {
        return request_adoption_invalid("executionBinding");
    }
    if (payload.get("launchPolicy").is_some() || payload.get("writeScope").is_some())
        && !authority.allows_session_launch_policy()
    {
        return api_error(
            403,
            "forbidden",
            if payload.get("launchPolicy").is_some() {
                "launchPolicy is accepted only over the owner-gated local IPC transport."
            } else {
                "writeScope is accepted only over the owner-gated local IPC transport."
            },
            None,
        );
    }
    let mut launch = match session_launch_from_payload(&payload) {
        Ok(launch) => launch,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    // Task 3 (#728): optional execution-binding parse. Closed-shape/contract/
    // syntax/expiry validation (execution_binding::parse +
    // validate_not_expired), then the root/child cross-field rule, both run
    // before familiar resolution — `SessionLaunch`/runtime metadata stay
    // free of this proof, per the normative launch precedence (§5.1).
    let execution_binding = match payload.get("executionBinding") {
        Some(value) => match crate::execution_binding::parse(value).and_then(|binding| {
            binding.validate_not_expired(UtcTime::now())?;
            Ok(binding)
        }) {
            Ok(binding) => Some(binding),
            Err(error) => return execution_binding_error(error),
        },
        None => None,
    };
    // The root/child cross-field rule and parent correlation (below) must
    // read `callerFamiliarId` at its raw, byte-exact presence — never
    // through `SessionLaunch.caller_familiar_id`, which trims/collapses for
    // its unrelated legacy unbound-launch display purpose (recorded as a
    // Coven Call later in this function) and must keep doing so unchanged.
    let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
    if let Some(binding) = execution_binding.as_ref() {
        if let Err(field) = validate_binding_relationship(binding, raw_caller_familiar_id) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": [field] })),
            );
        }
        // Task 5 (#728): a bound launch must never accept a top-level
        // `familiarId` that only matches after the legacy unbound-launch
        // trim (§2.4, §3.1 no-normalization rule). Compare the raw,
        // byte-exact payload value against the trimmed value
        // `SessionLaunch.familiar_id` already holds (and that
        // `resolve_familiar` below would otherwise silently accept); any
        // difference — leading/trailing whitespace, or any other value
        // that only normalizes into a match — is rejected as
        // `execution_binding_invalid` naming `familiarId`, before
        // resolution, the runtime, or the store. Unbound launches never
        // take this branch and keep their existing trim/collapse-to-None
        // behavior unchanged.
        if raw_top_level_familiar_id(&payload) != launch.familiar_id.as_deref() {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        }
    }
    let familiar_ctx =
        match session_launch::resolve_familiar(coven_home, launch.familiar_id.as_deref()) {
            Ok(familiar_ctx) => familiar_ctx,
            Err(session_launch::FamiliarError::Unknown { familiar_id, error }) => {
                // A bound launch gets a generic answer: echoing the submitted
                // id back, plus a resolver message that distinguishes "no such
                // familiar" from other failures, turns this endpoint into a
                // familiar-existence oracle for a caller that already proved
                // only its binding. Unbound launches keep the exact legacy
                // message and details for backward compatibility.
                if execution_binding.is_some() {
                    return api_error(
                        400,
                        "unknown_familiar",
                        "Familiar was not found.",
                        Some(json!({ "fields": ["familiarId"] })),
                    );
                }
                return api_error(
                    400,
                    "unknown_familiar",
                    &error.to_string(),
                    Some(json!({ "familiarId": familiar_id })),
                );
            }
            Err(session_launch::FamiliarError::LookupFailed(error)) => {
                return api_error(500, "familiar_lookup_failed", &error.to_string(), None);
            }
        };
    launch.familiar_id = familiar_ctx.as_ref().map(|familiar| familiar.id.clone());
    // Task 3 (#728): canonical familiar equality and, for a child binding,
    // parent lookup + exact correlation (§2.4). This only opens (and
    // thereby initializes) the store when there is an actual parent to look
    // up, i.e. a child binding — an unbound or root-bound launch must not
    // create any store side effect ahead of the maintenance gate below, per
    // the existing maintenance-before-store-open precedence (§5.1).
    let mut opened_conn: Option<rusqlite::Connection> = None;
    if let Some(binding) = execution_binding.as_ref() {
        let Some(familiar) = familiar_ctx.as_ref() else {
            return api_error(
                400,
                "execution_binding_invalid",
                "Bound launch requires familiarId.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        };
        if binding.familiar_id != familiar.id {
            return execution_binding_mismatch("executionBinding.familiarId");
        }
        if let Some(parent) = binding.parent.as_ref() {
            let conn = store::open_store(&store_path(coven_home))?;
            // Advisory pre-gate check, preserving the approved external
            // precedence (§5.1): fail fast on an already-invalid parent
            // reference before ever taking the maintenance gate. This is
            // *not* the authoritative check — a concurrent writer can still
            // sacrifice/delete `parent` between here and the maintenance
            // gate below, which is why the identical correlation runs again,
            // atomically with the child insert, inside a transaction after
            // the gate is acquired (see the `record.execution_binding`
            // revalidation near the insert below).
            // `validate_binding_relationship` already required
            // `raw_caller_familiar_id` to be an exact, present string for a
            // child binding, so `as_str()` is never the `Absent`/`Invalid`
            // case here.
            if let Err(response) =
                correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
            {
                return Ok(response);
            }
            opened_conn = Some(conn);
            // Test-only failpoint (issue #728 BLOCKER 1, final review): a
            // no-op in every non-test build. Deterministic concurrency tests
            // hook this to run a real concurrent write — e.g. sacrificing
            // this exact parent through a second connection — landing
            // precisely in the window this blocker closes: "between initial
            // validation and final insertion". See the in-transaction
            // revalidation immediately before the child insert below, which
            // is what actually protects against that window, not this
            // advisory check.
            parent_correlation_advisory_check_completed_failpoint();
        }
    }
    let writer = match crate::maintenance_gate::MaintenanceGate::discover_optional(Path::new(
        &launch.project_root,
    ))
    .and_then(|gate| match gate {
        Some(gate) => gate
            .acquire_writer(format!("daemon-session-{}", launch.id), "session")
            .map(Some),
        None => Ok(None),
    }) {
        Ok(writer) => writer,
        Err(error) => {
            let gate_error = error.downcast_ref::<crate::maintenance_gate::GateError>();
            let (code, details) = match gate_error {
                Some(crate::maintenance_gate::GateError::OwnerHeld(owner)) => (
                    "maintenance_locked",
                    Some(json!({ "owner": owner, "sessionId": launch.id })),
                ),
                Some(_) => (
                    "maintenance_state_invalid",
                    Some(json!({ "sessionId": launch.id })),
                ),
                None => (
                    "maintenance_gate_unavailable",
                    Some(json!({ "sessionId": launch.id })),
                ),
            };
            return api_error(423, code, &error.to_string(), details);
        }
    };
    let now = current_timestamp();
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: launch.id.clone(),
        project_root: launch.project_root.clone(),
        harness: launch.harness.clone(),
        title: launch.title.clone(),
        status: "running".to_string(),
        now,
        conversation_id: launch.conversation_id.clone(),
        familiar_id: familiar_ctx.as_ref().map(|familiar| familiar.id.clone()),
        execution_binding,
        labels: Vec::new(),
        visibility: None,
    });
    // Bound launches own their parent transaction. Delegations keep their
    // connection for Calls settlement. Only an independent launch borrows
    // the daemon writer, after maintenance admission and before execution.
    let path = store_path(coven_home);
    let shared = registration
        .filter(|_| record.execution_binding.is_none() && launch.caller_familiar_id.is_none());
    let dedicated = if let Some(shared) = shared {
        let result = shared.with_connection(&path, |conn| {
            crate::dispatch::or_reserved(store::insert_session(conn, &record))
        })?;
        if let Err(response) = result {
            return Ok(response);
        }
        None
    } else {
        let mut conn = match opened_conn {
            Some(conn) => conn,
            None => store::open_store(&path)?,
        };
        match record
            .execution_binding
            .as_ref()
            .and_then(|binding| binding.parent.as_ref())
        {
            Some(parent) => {
                // BLOCKER 1 (#728 final review): the pre-gate correlation above
                // is advisory only — a concurrent writer can sacrifice/delete
                // `parent`'s session between that check and this insert. Re-read
                // and revalidate it here, inside a SQLite IMMEDIATE transaction
                // on the very connection that performs the insert, and commit
                // both together. That makes final parent validation and child
                // admission a single atomic unit against concurrent writers,
                // with no persistent FK/uniqueness constraint added to the
                // schema.
                let caller_familiar_id = raw_caller_familiar_id.as_str();
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Err(response) = correlate_child_parent(&tx, parent, caller_familiar_id)? {
                    // Dropping `tx` without calling `commit()` rolls it back:
                    // no child row is ever inserted on a revalidation failure.
                    return Ok(response);
                }
                // A root a dispatch holds is refused here (#2095); dropping
                // `tx` rolls the admission back.
                if let Err(response) =
                    crate::dispatch::or_reserved(store::insert_session(&tx, &record))?
                {
                    return Ok(response);
                }
                tx.commit()?;
            }
            None => {
                if let Err(response) =
                    crate::dispatch::or_reserved(store::insert_session(&conn, &record))?
                {
                    return Ok(response);
                }
            }
        }
        Some(conn)
    };
    if let Err(error) = execute(&launch, writer) {
        // Don't propagate to the accept loop — that crashes the daemon.
        // Runtime launch failures are user-facing (missing harness CLI,
        // missing auth, child closed stdin during stream-mode init):
        // mark the session row failed and return a structured response
        // so the client surfaces the cause and the daemon stays up.
        // Cancellation can win while a large launch-time stdin prompt is
        // still being delivered. Preserve that terminal decision: only a row
        // that is still owned by the failing launch may transition to failed.
        let ownership_retained = error
            .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
            .is_some();
        if !ownership_retained {
            // Launch may have exhausted the process descriptor limit. Reuse
            // the admission connection instead of requiring a fresh open.
            let fail = |conn: &rusqlite::Connection| {
                store::update_session_status_if_current(
                    conn,
                    &record.id,
                    "running",
                    "failed",
                    None,
                    &current_timestamp(),
                )
            };
            if let Some(conn) = dedicated {
                fail(&conn)?;
            } else {
                shared
                    .context("missing launch writer")?
                    .with_connection(&path, fail)?;
            }
        }
        return api_error(
            500,
            "launch_failed",
            &error.to_string(),
            Some(json!({ "sessionId": record.id })),
        );
    }
    // Record the inter-familiar delegation as a Coven Call. Best-effort: a
    // write failure must not abort a successful launch.
    if let (Some(caller_id), Some(callee_id), Some(conn)) =
        (&launch.caller_familiar_id, &launch.familiar_id, dedicated)
    {
        if let Err(_err) = crate::coven_calls::emit_running_from(
            coven_home,
            &conn,
            caller_id,
            callee_id,
            &launch.prompt,
            Some(record.id.as_str()),
            None,
        ) {
            eprintln!("[coven-calls] warn: failed to record delegation: {_err}");
        }
        // A harness can be done before this point, and its exit then found
        // no call to close.
        crate::coven_calls::settle_session_or_warn(coven_home, &conn, &record.id, None);
    }
    json_response(201, &record)
}

pub(crate) fn validate_adopted_launch_structure(payload: &Value) -> Result<()> {
    let object = payload
        .as_object()
        .context("request body must be a JSON object")?;
    for field in ["projectRoot", "harness", "prompt"] {
        if object
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .is_none()
        {
            anyhow::bail!("request body requires string field `{field}`");
        }
    }
    for field in [
        "cwd",
        "model",
        "title",
        "conversationId",
        "familiarId",
        "callerFamiliarId",
        "launchMode",
    ] {
        if object.get(field).is_some_and(|value| !value.is_string()) {
            anyhow::bail!("request body field `{field}` must be a string");
        }
    }
    if let Some(conversation) = object.get("conversation").filter(|value| !value.is_null()) {
        let conversation = conversation
            .as_object()
            .context("conversation must be an object with `mode` and `id` fields")?;
        for field in ["mode", "id"] {
            if !conversation.get(field).is_some_and(Value::is_string) {
                anyhow::bail!("conversation.{field} must be a string");
            }
        }
    }
    if let Some(policy) = object.get("launchPolicy") {
        let policy = policy
            .as_object()
            .context("launchPolicy must be an object")?;
        for field in ["approval", "sandbox"] {
            if !policy.get(field).is_some_and(Value::is_string) {
                anyhow::bail!("launchPolicy.{field} must be a string");
            }
        }
        if let Some(add_dirs) = policy.get("addDirs") {
            let add_dirs = add_dirs
                .as_array()
                .context("launchPolicy.addDirs must be an array of strings")?;
            if add_dirs.iter().any(|value| !value.is_string()) {
                anyhow::bail!("launchPolicy.addDirs must be an array of strings");
            }
        }
    }
    Ok(())
}

fn request_adoption_error(error: crate::request_adoption::ValidationError) -> Result<ApiResponse> {
    use crate::request_adoption::ValidationError;
    let (code, path) = match error {
        ValidationError::Unsupported { path } => ("request_adoption_unsupported", path),
        ValidationError::Missing { path } | ValidationError::Invalid { path } => {
            ("request_adoption_invalid", path)
        }
    };
    api_error(
        400,
        code,
        "Request adoption is invalid.",
        Some(json!({ "fields": [path] })),
    )
}

fn request_adoption_invalid(field: &'static str) -> Result<ApiResponse> {
    api_error(
        400,
        "request_adoption_invalid",
        "Request adoption is invalid.",
        Some(json!({ "fields": [field] })),
    )
}

fn request_adoption_required() -> Result<ApiResponse> {
    api_error(
        400,
        "request_adoption_required",
        "Bound operation requires requestAdoption.",
        Some(json!({ "fields": ["requestAdoption"] })),
    )
}

fn adoption_conflict(field: &'static str) -> Result<ApiResponse> {
    api_error(
        409,
        "request_adoption_conflict",
        "Request adoption conflicts with retained evidence.",
        Some(json!({ "fields": [field] })),
    )
}

fn post_adoption_error(status: u16, code: &str, message: &str) -> Result<ApiResponse> {
    api_error(
        status,
        code,
        message,
        Some(json!({ "adopted": true, "delivery": "not_asserted" })),
    )
}

fn adopted_launch_resolution(
    conn: &rusqlite::Connection,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    match store::resolve_launch_adoption_with_authority(
        conn,
        adoption,
        binding,
        expected_authority_id,
    )? {
        store::AdoptionResolution::Absent => Ok(None),
        store::AdoptionResolution::Fenced => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )?))
        }
        store::AdoptionResolution::AuthorityLost => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )?))
        }
        store::AdoptionResolution::Replay { session, .. } => {
            Ok(Some(json_response(200, &session)?))
        }
        store::AdoptionResolution::Conflict { field } => Ok(Some(adoption_conflict(field)?)),
    }
}

fn adopted_launch_read_resolution(
    conn: &mut rusqlite::Connection,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    // Consume the transaction before returning so no read snapshot crosses
    // into the adoption gate or mutable admission work.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let resolution = adopted_launch_resolution(&tx, adoption, binding, expected_authority_id);
    tx.rollback()
        .context("failed to close adopted launch read transaction")?;
    resolution
}

pub(crate) fn launch_adopted_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
    expected_authority_id: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = validate_adopted_launch_structure(&payload) {
        return api_error(400, "invalid_request", &error.to_string(), None);
    }

    let Some(adoption_value) = payload.get("requestAdoption") else {
        return request_adoption_required();
    };
    let Some(binding_value) = payload.get("executionBinding") else {
        return request_adoption_invalid("executionBinding");
    };
    let binding = match crate::execution_binding::parse(binding_value) {
        Ok(binding) => binding,
        Err(error) => return execution_binding_error(error),
    };
    let adoption = match crate::request_adoption::parse(adoption_value) {
        Ok(adoption) => adoption,
        Err(error) => return request_adoption_error(error),
    };
    if adoption.request_digest != binding.request_digest {
        return request_adoption_invalid("requestAdoption.requestDigest");
    }

    let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
    if let Err(field) = validate_binding_relationship(&binding, raw_caller_familiar_id) {
        return api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": [field] })),
        );
    }
    let raw_familiar_id = raw_top_level_familiar_id(&payload);
    if raw_familiar_id.is_none_or(|value| value.is_empty() || value.trim() != value) {
        return api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": ["familiarId"] })),
        );
    }
    if raw_familiar_id != Some(binding.familiar_id.as_str()) {
        return execution_binding_mismatch("executionBinding.familiarId");
    }

    // Replay and retained conflicts are immutable evidence, so resolve them
    // before consulting any mutable launch admission state.
    let mut conn = store::open_store(&store_path(coven_home))?;
    if let Some(response) =
        adopted_launch_read_resolution(&mut conn, &adoption, &binding, expected_authority_id)?
    {
        return Ok(response);
    }

    let attempt_scope = [
        binding.principal_ref.as_str(),
        binding.project_digest.as_str(),
        binding.graph_id.as_str(),
        binding.node_id.as_str(),
        binding.attempt_id.as_str(),
    ];
    let adoption_gate = if let Some(deadline) = deadline {
        crate::adoption_gate::AdoptionGate::acquire_until(
            coven_home,
            &adoption.key,
            Some(&attempt_scope),
            deadline,
        )
        .map_err(|error| match error {
            crate::adoption_gate::GateAcquireError::Busy => {
                crate::adoption_resolution::ResolutionError::Busy
            }
            crate::adoption_gate::GateAcquireError::Io => {
                crate::adoption_resolution::ResolutionError::Store
            }
        })?
    } else {
        crate::adoption_gate::AdoptionGate::acquire(
            coven_home,
            &adoption.key,
            Some(&attempt_scope),
        )?
    };
    if let Some(response) =
        adopted_launch_read_resolution(&mut conn, &adoption, &binding, expected_authority_id)?
    {
        return Ok(response);
    }

    // The gate, but no SQLite writer transaction, remains held across mutable
    // filesystem, harness, roster, parent, and maintenance admission.
    if (payload.get("launchPolicy").is_some() || payload.get("writeScope").is_some())
        && !authority.allows_session_launch_policy()
    {
        return api_error(
            403,
            "forbidden",
            if payload.get("launchPolicy").is_some() {
                "launchPolicy is accepted only over the owner-gated local IPC transport."
            } else {
                "writeScope is accepted only over the owner-gated local IPC transport."
            },
            None,
        );
    }
    let mut launch = match session_launch_from_payload(&payload) {
        Ok(launch) => launch,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = binding.validate_not_expired(UtcTime::now()) {
        return execution_binding_error(error);
    }
    let familiar_ctx =
        match session_launch::resolve_familiar(coven_home, launch.familiar_id.as_deref()) {
            Ok(familiar_ctx) => familiar_ctx,
            Err(session_launch::FamiliarError::Unknown { .. }) => {
                return api_error(
                    400,
                    "unknown_familiar",
                    "Familiar was not found.",
                    Some(json!({ "fields": ["familiarId"] })),
                );
            }
            Err(session_launch::FamiliarError::LookupFailed(_)) => {
                return api_error(
                    500,
                    "familiar_lookup_failed",
                    "Familiar lookup failed.",
                    None,
                );
            }
        };
    let Some(familiar) = familiar_ctx.as_ref() else {
        return api_error(
            400,
            "execution_binding_invalid",
            "Bound launch requires familiarId.",
            Some(json!({ "fields": ["familiarId"] })),
        );
    };
    if binding.familiar_id != familiar.id {
        return execution_binding_mismatch("executionBinding.familiarId");
    }
    launch.familiar_id = Some(familiar.id.clone());

    if let Some(parent) = binding.parent.as_ref() {
        if let Err(response) =
            correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
        {
            return Ok(response);
        }
        parent_correlation_advisory_check_completed_failpoint();
    }

    let writer = match crate::maintenance_gate::MaintenanceGate::discover_optional(Path::new(
        &launch.project_root,
    ))
    .and_then(|gate| match gate {
        Some(gate) => gate
            .acquire_writer(format!("daemon-session-{}", launch.id), "session")
            .map(Some),
        None => Ok(None),
    }) {
        Ok(writer) => writer,
        Err(error) => {
            if let Some(response) = adopted_launch_read_resolution(
                &mut conn,
                &adoption,
                &binding,
                expected_authority_id,
            )? {
                return Ok(response);
            }
            let gate_error = error.downcast_ref::<crate::maintenance_gate::GateError>();
            let (code, details) = match gate_error {
                Some(crate::maintenance_gate::GateError::OwnerHeld(owner)) => (
                    "maintenance_locked",
                    Some(json!({ "owner": owner, "sessionId": launch.id })),
                ),
                Some(_) => (
                    "maintenance_state_invalid",
                    Some(json!({ "sessionId": launch.id })),
                ),
                None => (
                    "maintenance_gate_unavailable",
                    Some(json!({ "sessionId": launch.id })),
                ),
            };
            return api_error(423, code, &error.to_string(), details);
        }
    };
    #[cfg(test)]
    if writer.is_some() {
        adopted_launch_maintenance_acquired_test_hook();
    }

    let now = current_timestamp();
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: launch.id.clone(),
        project_root: launch.project_root.clone(),
        harness: launch.harness.clone(),
        title: launch.title.clone(),
        status: "created".to_string(),
        now: now.clone(),
        conversation_id: launch.conversation_id.clone(),
        familiar_id: familiar_ctx.as_ref().map(|familiar| familiar.id.clone()),
        execution_binding: Some(binding.clone()),
        labels: Vec::new(),
        visibility: None,
    });
    // Every final admission joins one FULL transaction, revalidates the saved
    // authority and exclusions, and commits before the runtime boundary.
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Busy,
            );
        }
        conn.busy_timeout(remaining.min(std::time::Duration::from_secs(5)))?;
    }
    crate::adoption_resolution::before_admission_commit();
    let retained_response = store::durable_transaction(&conn, || {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(crate::adoption_resolution::ResolutionError::Busy.into());
        }
        if let Some(response) =
            adopted_launch_resolution(&conn, &adoption, &binding, expected_authority_id)?
        {
            return Ok(Some(response));
        }
        if let Some(parent) = binding.parent.as_ref() {
            if let Err(response) =
                correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
            {
                return Ok(Some(response));
            }
        }
        if let Err(response) = crate::dispatch::or_reserved(store::insert_session(&conn, &record))?
        {
            // Nothing was written in this transaction, so the adoption key
            // stays unused and a later retry is a first attempt.
            return Ok(Some(response));
        }
        store::insert_launch_adoption(
            &conn,
            &Uuid::new_v4().to_string(),
            &record.id,
            &adoption,
            &binding,
            &now,
        )?;
        #[cfg(all(test, unix))]
        crate::adoption_resolution::faults::pause(
            crate::adoption_resolution::faults::FaultBoundary::BeforeAdoptionCommit,
        );
        Ok(None)
    })?;
    if let Some(response) = retained_response {
        return Ok(response);
    }
    // A replay may now observe durable `created`. The adopted runtime invokes
    // the terminal-safe publication callback at its exact ownership boundary.
    drop(adoption_gate);
    #[cfg(all(test, unix))]
    crate::adoption_resolution::faults::pause(
        crate::adoption_resolution::faults::FaultBoundary::AfterAdoptionCommitBeforeRuntime,
    );

    let mut ownership_callback_invoked = false;
    let mut ownership_publication_failed = false;
    let mut publish_runtime_ownership = || -> Result<()> {
        if ownership_callback_invoked {
            ownership_publication_failed = true;
            return Err(anyhow::Error::new(RuntimeOwnershipPublicationError));
        }
        ownership_callback_invoked = true;
        match store::update_session_status_if_current(
            &conn,
            &record.id,
            "created",
            "running",
            None,
            &current_timestamp(),
        ) {
            Ok(_) => Ok(()),
            Err(_) => {
                ownership_publication_failed = true;
                Err(anyhow::Error::new(RuntimeOwnershipPublicationError))
            }
        }
    };
    let launch_result =
        runtime.launch_adopted_session(&launch, writer, &mut publish_runtime_ownership);
    if let Err(error) = launch_result {
        if ownership_publication_failed
            || error
                .downcast_ref::<RuntimeOwnershipPublicationError>()
                .is_some()
        {
            return post_adoption_error(
                500,
                "launch_failed",
                "Session runtime status could not be persisted after adoption.",
            );
        }
        // A retained-ownership error means the runtime registry may still own
        // a killable handle, so `failed` would incorrectly fence cleanup.
        let ownership_retained = error
            .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
            .is_some();
        if !ownership_retained {
            let expected = if ownership_callback_invoked {
                "running"
            } else {
                "created"
            };
            let _ = store::update_session_status_if_current(
                &conn,
                &record.id,
                expected,
                "failed",
                None,
                &current_timestamp(),
            );
        }
        return post_adoption_error(
            500,
            "launch_failed",
            "Session runtime launch failed after adoption.",
        );
    }

    if !ownership_callback_invoked {
        return post_adoption_error(
            500,
            "launch_failed",
            "Session runtime status could not be persisted after adoption.",
        );
    }

    if let (Some(caller_id), Some(callee_id)) = (&launch.caller_familiar_id, &launch.familiar_id) {
        if let Err(_error) = crate::coven_calls::emit_running_from(
            coven_home,
            &conn,
            caller_id,
            callee_id,
            &launch.prompt,
            Some(record.id.as_str()),
            None,
        ) {
            eprintln!("[coven-calls] warn: failed to record adopted delegation");
        }
        // As for a plain launch: the session may already have ended.
        crate::coven_calls::settle_session_or_warn(coven_home, &conn, &record.id, None);
    }

    let persisted = match store::get_session(&conn, &record.id) {
        Ok(Some(persisted)) => persisted,
        Ok(None) | Err(_) => {
            return post_adoption_error(
                500,
                "launch_failed",
                "Session state could not be read after adoption.",
            );
        }
    };
    json_response(201, &persisted)
}

/// Maps a shape/contract/expiry violation from `execution_binding::parse` (or
/// `validate_not_expired`) onto the O2 error codes (§7): `Missing`/`Invalid`
/// become `400 execution_binding_invalid`, `Unsupported` becomes
/// `400 execution_binding_unsupported`, and `Expired` becomes
/// `409 execution_binding_expired`. Details name only the static field path —
/// never a caller-supplied value or digest.
fn execution_binding_error(
    error: crate::execution_binding::ValidationError,
) -> Result<ApiResponse> {
    use crate::execution_binding::ValidationError;
    match error {
        ValidationError::Invalid { path } | ValidationError::Missing { path } => api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": [path] })),
        ),
        ValidationError::Unsupported { path } => api_error(
            400,
            "execution_binding_unsupported",
            "Execution binding contract is unsupported.",
            Some(json!({ "fields": [path] })),
        ),
        ValidationError::Expired { path } => api_error(
            409,
            "execution_binding_expired",
            "Execution binding has expired.",
            Some(json!({ "fields": [path] })),
        ),
    }
}

/// `409 execution_binding_mismatch` naming only the mismatched field `path`
/// (never a value or digest), per §7.
fn execution_binding_mismatch(path: &'static str) -> Result<ApiResponse> {
    api_error(
        409,
        "execution_binding_mismatch",
        "Execution binding does not match the stored session.",
        Some(json!({ "fields": [path] })),
    )
}

/// Correlates a child binding's `parent.*` fields against the session
/// referenced by `parent.session_id` (issue #728 Task 3, §2.4), reading
/// through `conn` — a plain connection for the advisory pre-gate check, or a
/// SQLite IMMEDIATE transaction for the authoritative revalidation performed
/// immediately before the child row is inserted (BLOCKER 1, final review).
/// Both call sites in `launch_session` share this single implementation so
/// the rules, error codes, and field paths cannot drift between them.
///
/// Correlates against the referenced parent's own `SessionRecord.familiar_id`
/// — the canonical id Coven actually persisted for that session — never
/// against the parent binding's internal `executionBinding.familiarId`,
/// which is an independent, Psyche-opaque value that may legitimately
/// differ. `caller_familiar_id` must already be an exact, present string for
/// a child binding (`validate_binding_relationship` enforces this before
/// either call site runs), so a `None` here can only ever fail correlation,
/// never bypass it.
///
/// Returns `Ok(Err(response))` — never a bare `Err` — for every correlation
/// failure, so a caller can propagate the exact structured API response
/// without constructing it twice or leaking the parent/caller values it
/// deliberately omits from every response body.
fn correlate_child_parent(
    conn: &rusqlite::Connection,
    parent: &crate::execution_binding::ExecutionBindingParent,
    caller_familiar_id: Option<&str>,
) -> Result<std::result::Result<(), ApiResponse>> {
    let Some(parent_session) = store::get_session(conn, &parent.session_id)? else {
        return Ok(Err(api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "fields": ["parent.sessionId"] })),
        )?));
    };
    let Some(parent_binding) = parent_session.execution_binding.as_ref() else {
        return Ok(Err(execution_binding_mismatch("parent.sessionId")?));
    };
    if parent_session.familiar_id.as_deref() != caller_familiar_id {
        return Ok(Err(execution_binding_mismatch("callerFamiliarId")?));
    }
    if parent_binding.graph_id != parent.graph_id {
        return Ok(Err(execution_binding_mismatch("parent.graphId")?));
    }
    if parent_binding.node_id != parent.node_id {
        return Ok(Err(execution_binding_mismatch("parent.nodeId")?));
    }
    if parent_binding.attempt_id != parent.attempt_id {
        return Ok(Err(execution_binding_mismatch("parent.attemptId")?));
    }
    Ok(Ok(()))
}

/// Test-only failpoint fired immediately after the advisory pre-gate parent
/// correlation succeeds for a child binding (issue #728 BLOCKER 1, final
/// review). Compiles to a genuine no-op in every non-test build — see the
/// `#[cfg(not(test))]` sibling below — so it costs nothing and changes
/// nothing outside `cargo test`. Deterministic concurrency tests install a
/// hook (via `tests::ParentCorrelationFailpointGuard`) that performs a real
/// concurrent write, such as sacrificing the just-validated parent through a
/// second connection, at exactly this point: the window between the initial
/// (pre-gate) validation and the final (in-transaction) insertion. This lets
/// a test prove the in-transaction revalidation below — not this advisory
/// check — is what actually protects the insert, without any sleep or
/// timing guess.
#[cfg(test)]
fn parent_correlation_advisory_check_completed_failpoint() {
    tests::PARENT_CORRELATION_FAILPOINT.with(|hook| {
        if let Some(callback) = hook.borrow_mut().as_mut() {
            callback();
        }
    });
}

#[cfg(not(test))]
#[inline(always)]
fn parent_correlation_advisory_check_completed_failpoint() {}

#[cfg(test)]
/// Runs a one-shot callback after a real maintenance writer is acquired and
/// before the authoritative SQLite transaction begins.
fn adopted_launch_maintenance_acquired_test_hook() {
    let callback =
        tests::ADOPTED_LAUNCH_MAINTENANCE_ACQUIRED_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(test)]
fn adopted_input_before_gate_test_hook() {
    let callback = tests::ADOPTED_INPUT_BEFORE_GATE_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(not(test))]
#[inline(always)]
fn adopted_input_before_gate_test_hook() {}

#[cfg(test)]
fn adopted_input_precommit_test_hook() {
    let callback = tests::ADOPTED_INPUT_PRECOMMIT_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(not(test))]
#[inline(always)]
fn adopted_input_precommit_test_hook() {}

/// A bound-mutation proof failure (issue #728 Task 4, §4). Distinct from
/// [`crate::execution_binding::ValidationError`] because an absent
/// `executionBinding` field, or one missing a required member, must map to
/// `400 execution_binding_required` here — not the shape-focused
/// `execution_binding_invalid` that `execution_binding::parse` normally
/// reports for a `Missing` field when parsing a launch-time binding.
#[derive(Debug)]
enum BoundProofError {
    /// `executionBinding` is entirely absent, or present but missing one or
    /// more required members (root or `parent`).
    Required { path: &'static str },
    /// `executionBinding` is present and complete but fails shape/syntax
    /// (`Invalid`) or names an unsupported contract (`Unsupported`).
    Validation(crate::execution_binding::ValidationError),
    /// `executionBinding` parses and validates but does not exactly match
    /// the session's stored binding at `path`.
    Mismatch { path: &'static str },
}

/// Parses and shape-validates the `executionBinding` proof carried by a
/// bound-mutation request, independent of any stored session binding. This
/// is the structural half of `require_bound_proof` — closed shape,
/// contract, and per-field syntax only — factored out so routes that must
/// validate O2 shape *before* deciding whether a target session is bound
/// (issue #728 Task 6, §4) can run it without a `stored` binding to compare
/// against. See `BoundProofError` for how parse outcomes map onto the O2
/// error taxonomy.
fn parse_execution_binding_proof(
    payload: &Value,
) -> std::result::Result<crate::execution_binding::ExecutionBinding, BoundProofError> {
    let Some(value) = payload.get("executionBinding") else {
        return Err(BoundProofError::Required {
            path: "executionBinding",
        });
    };
    crate::execution_binding::parse(value).map_err(|error| match error {
        crate::execution_binding::ValidationError::Missing { path } => {
            BoundProofError::Required { path }
        }
        other => BoundProofError::Validation(other),
    })
}

/// Parses and exact-matches the `executionBinding` proof required by a
/// bound input/kill request against the session's `stored` binding. See
/// `BoundProofError` for how parse outcomes map onto the O2 error taxonomy.
fn require_bound_proof(
    payload: &Value,
    stored: &crate::execution_binding::ExecutionBinding,
) -> std::result::Result<crate::execution_binding::ExecutionBinding, BoundProofError> {
    let supplied = parse_execution_binding_proof(payload)?;
    if let Some(path) = stored.first_mismatch_path(&supplied) {
        return Err(BoundProofError::Mismatch { path });
    }
    Ok(supplied)
}

/// Maps a [`BoundProofError`] onto its O2 response, per §7: absent/incomplete
/// proof is `400 execution_binding_required`; malformed shape or unsupported
/// contract reuse [`execution_binding_error`]; an exact mismatch is
/// `409 execution_binding_mismatch` naming only the mismatched field path.
fn bound_proof_error_response(error: BoundProofError) -> Result<ApiResponse> {
    match error {
        BoundProofError::Required { path } => api_error(
            400,
            "execution_binding_required",
            "Bound operation requires a complete executionBinding.",
            Some(json!({ "fields": [path] })),
        ),
        BoundProofError::Validation(error) => execution_binding_error(error),
        BoundProofError::Mismatch { path } => execution_binding_mismatch(path),
    }
}

/// The raw, byte-exact presence/value of the top-level `callerFamiliarId`
/// launch field, read directly from the JSON payload rather than through
/// `SessionLaunch.caller_familiar_id` (which trims and collapses an
/// empty/whitespace-only value into `None` for its unrelated legacy
/// unbound-launch display purpose). Bound-launch validation (§2.4, §3.1)
/// must never trim, case-fold, or otherwise normalize this field: a present
/// `null`, non-string, empty, or whitespace-padded value is a distinct
/// syntax failure, not an absent field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawCallerFamiliarId<'a> {
    /// The `callerFamiliarId` key is entirely absent from the payload.
    Absent,
    /// The key is present with an exact, non-empty, unpadded string value.
    Present(&'a str),
    /// The key is present but its value is `null`, not a string, empty, or
    /// carries leading/trailing whitespace (including whitespace-only).
    Invalid,
}

impl<'a> RawCallerFamiliarId<'a> {
    /// The exact byte value when present and valid; `None` otherwise.
    fn as_str(self) -> Option<&'a str> {
        match self {
            RawCallerFamiliarId::Present(id) => Some(id),
            RawCallerFamiliarId::Absent | RawCallerFamiliarId::Invalid => None,
        }
    }
}

/// Reads `callerFamiliarId` directly from the raw request payload with no
/// normalization, per §3.1.
fn raw_caller_familiar_id(payload: &Value) -> RawCallerFamiliarId<'_> {
    match payload.get("callerFamiliarId") {
        None => RawCallerFamiliarId::Absent,
        Some(Value::String(id)) if !id.is_empty() && id.trim() == id.as_str() => {
            RawCallerFamiliarId::Present(id.as_str())
        }
        Some(_) => RawCallerFamiliarId::Invalid,
    }
}

/// Reads the raw, byte-exact top-level `familiarId` launch field directly
/// from the request payload, with no normalization applied — unlike
/// `SessionLaunch.familiar_id`, which trims and collapses an empty/
/// whitespace-only value to `None` for its legacy unbound-launch
/// resolution purpose (and must keep doing so unchanged for unbound
/// launches). A bound launch (§2.4, §3.1) compares this raw value against
/// that trimmed one to reject any value that only matches after
/// normalization. Returns `None` when the key is absent or is not a JSON
/// string.
fn raw_top_level_familiar_id(payload: &Value) -> Option<&str> {
    payload.get("familiarId").and_then(Value::as_str)
}

/// Enforces the root/child cross-field rule (§2.4): a root binding requires
/// `parent`, `delegationDigest`, and `callerFamiliarId` to be entirely
/// absent; a child binding requires all three to be present. Any other
/// combination is inconsistent. `callerFamiliarId` lives outside the parsed
/// `executionBinding` object (it is a top-level launch field), so this
/// cross-field check stays at the route level rather than inside
/// `execution_binding::parse`. Returns the single field path responsible for
/// the inconsistency on failure.
///
/// A raw `callerFamiliarId` that is present but invalid (`null`, non-string,
/// empty, or whitespace-padded) always fails at `callerFamiliarId`,
/// independent of `parent`/`delegationDigest`: it must never be collapsed
/// into "absent", which would otherwise let a malformed value silently
/// validate as a root binding (§3.1).
fn validate_binding_relationship(
    binding: &crate::execution_binding::ExecutionBinding,
    caller_familiar_id: RawCallerFamiliarId<'_>,
) -> std::result::Result<(), &'static str> {
    if caller_familiar_id == RawCallerFamiliarId::Invalid {
        return Err("callerFamiliarId");
    }
    match (
        &binding.parent,
        &binding.delegation_digest,
        caller_familiar_id.as_str(),
    ) {
        (None, None, None) => Ok(()),
        (Some(_), Some(_), Some(_)) => Ok(()),
        (None, _, _) => Err("executionBinding.parent"),
        (Some(_), None, _) => Err("executionBinding.delegationDigest"),
        (Some(_), Some(_), None) => Err("callerFamiliarId"),
    }
}

const MAX_EXTERNAL_SESSION_LABELS: usize = 16;
const MAX_EXTERNAL_SESSION_LABEL_BYTES: usize = 64;

fn external_session_labels(payload: &Value) -> Result<Vec<String>> {
    let Some(value) = payload.get("labels") else {
        return Ok(Vec::new());
    };
    let labels = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("labels must be an array"))?;
    if labels.len() > MAX_EXTERNAL_SESSION_LABELS {
        anyhow::bail!("labels must contain at most {MAX_EXTERNAL_SESSION_LABELS} entries");
    }

    let mut parsed = Vec::with_capacity(labels.len());
    let mut seen = HashSet::with_capacity(labels.len());
    for value in labels {
        let label = value
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("every label must be a string"))?;
        if label.is_empty() || label.len() > MAX_EXTERNAL_SESSION_LABEL_BYTES {
            anyhow::bail!(
                "every label must contain 1 to {MAX_EXTERNAL_SESSION_LABEL_BYTES} ASCII bytes"
            );
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
        {
            anyhow::bail!("labels may contain only ASCII alphanumeric characters or . _ : -");
        }
        if !seen.insert(label) {
            anyhow::bail!("labels must not contain duplicates");
        }
        parsed.push(label.to_string());
    }
    Ok(parsed)
}

fn register_external_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if payload.get("requestAdoption").is_some() {
        return request_adoption_invalid("requestAdoption");
    }
    // Task 3 (#728, §6): reject any executionBinding at all, before reading
    // any registration field. Coven does not supervise an externally
    // registered runtime and cannot honor bound-operation guarantees for it.
    if payload.get("executionBinding").is_some() {
        return api_error(
            400,
            "execution_binding_invalid",
            "External sessions cannot carry execution bindings.",
            Some(json!({ "fields": ["executionBinding"] })),
        );
    }
    let id = match required_string(&payload, "id") {
        Ok(id) => id,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let project_root = match required_string(&payload, "projectRoot") {
        Ok(r) => r,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let harness = match required_string(&payload, "harness") {
        Ok(h) => h,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let labels = match external_session_labels(&payload) {
        Ok(labels) => labels,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("External session")
        .to_string();
    let transcript_path = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .map(str::to_string);
    let now = current_timestamp();
    let record = store::SessionRecord {
        id,
        project_root,
        harness,
        title,
        status: "running".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels,
        visibility: "private".to_string(),
        external: true,
        transcript_path,
    };
    let path = store_path(coven_home);
    match runtime.registration_writer() {
        Some(writer) => {
            writer.with_connection(&path, |conn| persist_external_session(conn, record))
        }
        None => persist_external_session(&store::open_store(&path)?, record),
    }
}

fn persist_external_session(
    conn: &rusqlite::Connection,
    record: store::SessionRecord,
) -> Result<ApiResponse> {
    // Idempotent: if a row with this id already exists, return 200 with the
    // existing record rather than failing.
    let inserted =
        match crate::dispatch::or_reserved(store::insert_session_if_absent(conn, &record))? {
            Ok(inserted) => inserted,
            Err(response) => return Ok(response),
        };
    let status = if inserted { 201 } else { 200 };
    // Re-read so the response always reflects the persisted row.
    let persisted =
        store::get_session(conn, &record.id)?.context("registered session missing after commit")?;
    // If the insert was skipped (inserted == false) and the existing row is
    // NOT external, a daemon-managed session already holds this id — reject
    // rather than silently aliasing it.
    if !inserted && !persisted.external {
        return api_error(
            409,
            "session_id_conflict",
            "A daemon-managed session with this id already exists.",
            Some(json!({ "sessionId": &persisted.id })),
        );
    }
    json_response(status, &persisted)
}

fn complete_external_session(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let payload: Value = body
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    let exit_code: Option<i32> = payload
        .get("exitCode")
        .and_then(Value::as_i64)
        .map(|c| c as i32);
    let status = match exit_code {
        Some(code) if code != 0 => "failed",
        _ => "completed",
    };
    with_write_store(pool, coven_home, |conn| {
        match store::get_session(conn, session_id)? {
            None => api_error(
                404,
                "session_not_found",
                "Session was not found.",
                Some(json!({ "sessionId": session_id })),
            ),
            Some(session) if !session.external => api_error(
                422,
                "not_external_session",
                "POST /sessions/<id>/complete is only valid for externally-registered sessions. Use POST /sessions/<id>/kill for daemon-managed sessions.",
                Some(json!({ "sessionId": session_id })),
            ),
            Some(_) => {
                store::update_session_status(
                    conn,
                    session_id,
                    status,
                    exit_code,
                    &current_timestamp(),
                )?;
                crate::coven_calls::settle_session_or_warn(coven_home, conn, session_id, None);
                let updated = store::get_session(conn, session_id)?.expect("session vanished");
                json_response(200, &updated)
            }
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HandoffClaimRequest {
    expected_generation: i64,
    claimant: String,
    idempotency_key: String,
    destination_workspace: WorkspaceSnapshot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HandoffAcknowledgementRequest {
    claimant: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HandoffContinuationRequest {
    destination: String,
}

fn emit_handoff(coven_home: &Path, session_id: &str, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let packet: HandoffPacketV1 = match serde_json::from_value(payload) {
        Ok(packet) => packet,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = packet.validate(session_id) {
        return handoff_error(error, session_id);
    }
    let packet = match packet.redacted() {
        Ok(packet) => packet,
        Err(error) => return handoff_error(error, session_id),
    };
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    let workspace = WorkspaceSnapshot::capture(Path::new(&session.project_root));
    let now = current_timestamp();
    let record = store::create_handoff(
        &mut conn,
        &format!("handoff_{}", Uuid::new_v4()),
        session_id,
        &serde_json::to_string(&packet)?,
        &serde_json::to_string(&workspace)?,
        &now,
    )?;
    json_response(
        201,
        &json!({
            "eventCursor": record.event_cursor,
            "handoff": record,
            "packet": packet,
            "workspace": workspace,
        }),
    )
}

fn list_session_handoffs(
    coven_home: &Path,
    session_id: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let handoffs = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store::list_handoffs(conn, session_id)?))
    })?;
    let Some(mut handoffs) = handoffs else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    if query_param(query, "latest") == Some("true") {
        handoffs = handoffs.into_iter().rev().take(1).collect();
    }
    json_response(200, &json!({ "handoffs": handoffs }))
}

fn claim_session_handoff(coven_home: &Path, path: &str, body: Option<&str>) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/claim") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffClaimRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if request.claimant.trim().is_empty() || request.idempotency_key.trim().is_empty() {
        return api_error(
            400,
            "invalid_request",
            "claimant and idempotencyKey must be non-empty.",
            None,
        );
    }
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(404, "session_not_found", "Session was not found.", None);
    };
    let source_workspace: WorkspaceSnapshot = serde_json::from_str(&handoff.workspace_json)
        .context("stored handoff workspace snapshot is invalid")?;
    let current_workspace = WorkspaceSnapshot::capture(Path::new(&session.project_root));
    if !source_workspace.compatible_with(&current_workspace)
        || !source_workspace.compatible_with(&request.destination_workspace)
    {
        return api_error(
            409,
            "workspace_diverged",
            "Source or destination workspace does not match the handoff snapshot.",
            Some(json!({ "handoffId": handoff_id, "generation": handoff.generation })),
        );
    }
    let claimed = match store::claim_handoff(
        &mut conn,
        handoff_id,
        request.expected_generation,
        &request.claimant,
        &request.idempotency_key,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    json_response(
        200,
        &json!({ "handoff": claimed, "sourceInputFenced": true }),
    )
}

fn acknowledge_session_handoff(
    coven_home: &Path,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/ack") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffAcknowledgementRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let acknowledged = match store::acknowledge_handoff(
        &mut conn,
        handoff_id,
        &request.claimant,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    json_response(200, &json!({ "handoff": acknowledged }))
}

fn import_handoff_continuation(
    coven_home: &Path,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/continuations") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffContinuationRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if request.destination.trim().is_empty() {
        return api_error(
            400,
            "invalid_request",
            "destination must be non-empty.",
            None,
        );
    }
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let already_imported = handoff.state == "continued";
    let packet: HandoffPacketV1 =
        serde_json::from_str(&handoff.packet_json).context("stored handoff packet is invalid")?;
    let continuation = match store::create_handoff_continuation(
        &mut conn,
        &format!("continuation_{}", Uuid::new_v4()),
        handoff_id,
        &request.destination,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    let prompt = packet.continuation_prompt()?;
    if !already_imported {
        insert_event(
            &conn,
            coven_home,
            session_id,
            "handoff.continuation_imported",
            json!({ "handoffId": handoff_id, "generation": handoff.generation, "continuationId": continuation.id }),
        )?;
    }
    json_response(
        201,
        &json!({
            "continuation": continuation,
            "packet": packet,
            "prompt": prompt,
            "provenance": { "sourceSessionId": session_id, "handoffId": handoff_id, "generation": handoff.generation },
        }),
    )
}

fn handoff_route_parts<'a>(path: &'a str, suffix: &str) -> Option<(&'a str, &'a str)> {
    let rest = path.strip_prefix("/sessions/")?.strip_suffix(suffix)?;
    let (session_id, handoff_id) = rest.split_once("/handoffs/")?;
    (!session_id.is_empty() && !handoff_id.is_empty()).then_some((session_id, handoff_id))
}

fn handoff_error(error: anyhow::Error, session_id: &str) -> Result<ApiResponse> {
    let message = error.to_string();
    let (status, code, copy) = if message == "too_large" {
        (
            413,
            "handoff_too_large",
            "Handoff packet exceeds the 64 KiB limit.",
        )
    } else if message.starts_with("schema_mismatch") {
        (
            400,
            "handoff_schema_mismatch",
            "Handoff packet schema is not supported.",
        )
    } else if message.starts_with("missing_field") {
        (
            400,
            "handoff_missing_field",
            "Handoff packet has a required empty field.",
        )
    } else if message == "session_mismatch" {
        (
            422,
            "handoff_session_mismatch",
            "Handoff packet belongs to another session.",
        )
    } else if message == "stale_generation" {
        (
            409,
            "handoff_stale_generation",
            "Handoff generation is stale.",
        )
    } else if message == "handoff_already_claimed" {
        (
            409,
            "handoff_already_claimed",
            "Handoff was already claimed by another destination.",
        )
    } else if message == "source_input_in_flight" {
        (
            409,
            "source_input_in_flight",
            "Source input is still in flight; retry the takeover.",
        )
    } else if message == "transcript_diverged" {
        (
            409,
            "transcript_diverged",
            "Source transcript changed after the handoff snapshot.",
        )
    } else if message == "claimant_mismatch" {
        (
            409,
            "handoff_claimant_mismatch",
            "Only the claimant may acknowledge this handoff.",
        )
    } else if message == "source_acknowledgement_required" {
        (
            409,
            "source_acknowledgement_required",
            "Source acknowledgement is required before continuation import.",
        )
    } else {
        (
            409,
            "handoff_state_conflict",
            "Handoff state does not permit this operation.",
        )
    };
    api_error(status, code, copy, Some(json!({ "sessionId": session_id })))
}

fn session_launch_from_payload(payload: &Value) -> Result<SessionLaunch> {
    let project_root = required_string(payload, "projectRoot")?;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let paths = session_launch::resolve_launch_paths(Path::new(&project_root), cwd.map(Path::new))
        .map_err(|error| match error {
            session_launch::LaunchPathError::ProjectRoot(error) => {
                error.context("failed to resolve projectRoot")
            }
            session_launch::LaunchPathError::Cwd(error) => error,
        })?;
    let harness = required_string(payload, "harness")?;
    // Validate against the supported harness set up-front (client error)
    // instead of letting the runtime's arg builder surface it later as a
    // 500. Bonus: rejecting here means we never insert a session row for
    // a launch that can't possibly succeed. Availability is deliberately
    // not required (HarnessCheck::Configured): a configured-but-missing
    // binary is surfaced by the runtime as a structured launch failure.
    session_launch::validate_harness(&harness, session_launch::HarnessCheck::Configured)?;
    let launch_mode = launch_mode_from_payload(payload)?;
    let mut launch_policy = launch_policy_from_payload(payload, &harness, launch_mode)?;
    if let Some(value) = payload.get("writeScope") {
        anyhow::ensure!(
            launch_policy.is_none(),
            "writeScope cannot be combined with launchPolicy"
        );
        anyhow::ensure!(
            harness == "claude" && launch_mode == HarnessLaunchMode::Stream,
            "writeScope requires a Claude streamed launch"
        );
        launch_policy = Some(LaunchPolicy::ClaudeScopedWrite(
            crate::claude_write_scope::ClaudeWriteScope::from_value(value.clone(), &paths.cwd)?,
        ));
    }
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToOwned::to_owned);
    let prompt = required_string(payload, "prompt")?;
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(&prompt)
        .to_string();

    let conversation = conversation_from_payload(payload)?;
    let conversation_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);
    let familiar_id = payload
        .get("familiarId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);
    let caller_familiar_id = payload
        .get("callerFamiliarId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);

    let stream_text = match payload.get("streamText") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => {
            anyhow::ensure!(
                launch_mode == HarnessLaunchMode::Stream
                    && (harness == "claude"
                        || (harness == "agy"
                            && matches!(
                                launch_policy,
                                Some(
                                    LaunchPolicy::EnforcedPermission(
                                        crate::harness::Permission::ReadOnly
                                    ) | LaunchPolicy::AntigravityEditTurn
                                )
                            ))),
                "streamText requires a Claude or policy-enforced Antigravity stream"
            );
            true
        }
        _ => anyhow::bail!("streamText must be a boolean"),
    };
    if matches!(launch_policy, Some(LaunchPolicy::AntigravityEditTurn)) {
        anyhow::ensure!(
            stream_text
                && paths.cwd == paths.project_root
                && paths.cwd.parent().is_some()
                && !prompt.trim().is_empty()
                && conversation.is_none()
                && conversation_id.is_none()
                && familiar_id.is_none()
                && caller_familiar_id.is_none(),
            "Antigravity edits require one fresh project prompt"
        );
    }
    Ok(SessionLaunch {
        stream_text,
        id: Uuid::new_v4().to_string(),
        project_root: paths.project_root.to_string_lossy().into_owned(),
        cwd: paths.cwd.to_string_lossy().into_owned(),
        harness,
        model,
        launch_mode,
        launch_policy,
        prompt,
        title,
        conversation,
        conversation_id,
        familiar_id,
        caller_familiar_id,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LaunchPolicyPayload {
    approval: String,
    sandbox: String,
    #[serde(default)]
    add_dirs: Vec<String>,
}

fn launch_policy_from_payload(
    payload: &Value,
    harness: &str,
    launch_mode: HarnessLaunchMode,
) -> Result<Option<LaunchPolicy>> {
    let Some(value) = payload.get("launchPolicy") else {
        return Ok(None);
    };
    // Older daemons reject this policy rather than silently launching agy
    // with its broader defaults. Only local owner IPC accepts launchPolicy.
    if harness == "agy" {
        if launch_mode == HarnessLaunchMode::Stream
            && value == &json!({"sandbox":"accept-edits","approval":"one-turn"})
        {
            return Ok(Some(LaunchPolicy::AntigravityEditTurn));
        }
        anyhow::ensure!(
            launch_mode == HarnessLaunchMode::Stream
                && value == &json!({"sandbox":"read-only","approval":"never"}),
            "Antigravity chat requires an exact read-only or one-turn edit policy"
        );
        return Ok(Some(LaunchPolicy::EnforcedPermission(
            crate::harness::Permission::ReadOnly,
        )));
    }
    let requested: LaunchPolicyPayload = serde_json::from_value(value.clone()).context(
        "launchPolicy must be an object with approval, sandbox, and optional addDirs fields",
    )?;
    anyhow::ensure!(
        requested.approval == "never",
        "launchPolicy.approval must be exactly `never`"
    );
    anyhow::ensure!(
        requested.sandbox == "workspace-write",
        "launchPolicy.sandbox must be exactly `workspace-write`"
    );
    anyhow::ensure!(
        harness == "codex" && launch_mode == HarnessLaunchMode::NonInteractive,
        "launchPolicy is supported only for Codex nonInteractive launches"
    );

    let mut seen = HashSet::new();
    let mut add_dirs = Vec::with_capacity(requested.add_dirs.len());
    for (index, raw_dir) in requested.add_dirs.into_iter().enumerate() {
        anyhow::ensure!(
            !raw_dir.is_empty() && raw_dir.trim() == raw_dir,
            "launchPolicy.addDirs[{index}] must be a non-empty path without surrounding whitespace"
        );
        let requested_path = Path::new(&raw_dir);
        anyhow::ensure!(
            requested_path.is_absolute(),
            "launchPolicy.addDirs[{index}] must be an absolute path"
        );
        let resolved = project::canonical_project_root(requested_path).with_context(|| {
            format!("launchPolicy.addDirs[{index}] must resolve to an existing directory")
        })?;
        anyhow::ensure!(
            resolved.is_dir(),
            "launchPolicy.addDirs[{index}] must resolve to an existing directory"
        );
        if seen.insert(resolved.clone()) {
            add_dirs.push(resolved.to_string_lossy().into_owned());
        }
    }

    Ok(Some(LaunchPolicy::unattended_workspace_write(add_dirs)))
}

fn launch_mode_from_payload(payload: &Value) -> Result<HarnessLaunchMode> {
    match payload.get("launchMode").and_then(Value::as_str) {
        Some("interactive") | None => Ok(HarnessLaunchMode::Interactive),
        Some("nonInteractive") => Ok(HarnessLaunchMode::NonInteractive),
        Some("stream") => Ok(HarnessLaunchMode::Stream),
        Some(other) => anyhow::bail!(
            "launchMode must be `interactive`, `nonInteractive`, or `stream`, got `{other}`"
        ),
    }
}

fn conversation_from_payload(payload: &Value) -> Result<Option<ConversationHint>> {
    let Some(value) = payload.get("conversation") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let object = value
        .as_object()
        .context("conversation must be an object with `mode` and `id` fields")?;
    let mode = object
        .get("mode")
        .and_then(Value::as_str)
        .context("conversation.mode is required and must be `init` or `resume`")?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .context("conversation.id is required and must be a non-empty string")?
        .to_string();
    // The id is forwarded verbatim as the value of the harness CLI's
    // `--session-id`/`--resume`/`resume` argument. Restrict it to an unambiguous,
    // shell-safe charset so untrusted text can never inject extra arguments or —
    // on Windows, where a `.cmd` shim re-parses the command line through cmd.exe —
    // shell metacharacters. UUIDs and opaque slugs pass; whitespace and
    // metacharacters (& | < > ^ % " $ etc.) do not.
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        anyhow::bail!("conversation.id must contain only letters, digits, '-', '_', or '.'");
    }
    match mode {
        "init" => Ok(Some(ConversationHint::Init { id })),
        "resume" => Ok(Some(ConversationHint::Resume { id })),
        other => anyhow::bail!("conversation.mode must be `init` or `resume`, got `{other}`"),
    }
}

fn required_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .with_context(|| format!("request body requires string field `{field}`"))
}

fn adopted_input_response(status: u16, replayed: bool) -> Result<ApiResponse> {
    json_response(
        status,
        &json!({
            "adopted": true,
            "replayed": replayed,
            "delivery": "not_asserted",
        }),
    )
}

fn adopted_input_resolution(
    conn: &rusqlite::Connection,
    session_id: &str,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    match store::resolve_input_adoption_with_authority(
        conn,
        session_id,
        adoption,
        binding,
        expected_authority_id,
    )? {
        store::AdoptionResolution::Absent => Ok(None),
        store::AdoptionResolution::Fenced => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )?))
        }
        store::AdoptionResolution::AuthorityLost => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )?))
        }
        store::AdoptionResolution::Replay { .. } => Ok(Some(adopted_input_response(200, true)?)),
        store::AdoptionResolution::Conflict { field } => Ok(Some(adoption_conflict(field)?)),
    }
}

fn adopted_input_read_resolution(
    conn: &mut rusqlite::Connection,
    session_id: &str,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let resolution = adopted_input_resolution(
        &transaction,
        session_id,
        adoption,
        binding,
        expected_authority_id,
    );
    transaction
        .rollback()
        .context("failed to close adopted input read transaction")?;
    resolution
}

fn session_handoff_active_response(session_id: &str) -> Result<ApiResponse> {
    api_error(
        409,
        "session_handoff_active",
        "Session input is fenced by a committed handoff takeover.",
        Some(json!({ "sessionId": session_id })),
    )
}

fn acquire_input_adoption_gate(
    coven_home: &Path,
    request_key: &str,
) -> Result<crate::adoption_gate::AdoptionGate> {
    // Serialize only same-home/key acquisition inside this process so two
    // first-open contenders cannot race lock-file creation. The OS-backed gate
    // remains the cross-process authority and is held after this guard drops.
    type ProcessGate = std::sync::Weak<Mutex<()>>;
    type ProcessGateKey = (PathBuf, String);
    static PROCESS_GATES: OnceLock<Mutex<BTreeMap<ProcessGateKey, ProcessGate>>> = OnceLock::new();
    let digest = Sha256::digest(request_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let process_gate_key = (coven_home.to_path_buf(), digest);
    let process_gate = {
        let process_gates = PROCESS_GATES.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut gates = process_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gates.retain(|_, gate| gate.strong_count() > 0);
        match gates.get(&process_gate_key).and_then(ProcessGate::upgrade) {
            Some(gate) => gate,
            None => {
                let gate = std::sync::Arc::new(Mutex::new(()));
                gates.insert(process_gate_key, std::sync::Arc::downgrade(&gate));
                gate
            }
        }
    };
    let _process_guard = process_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::adoption_gate::AdoptionGate::acquire(coven_home, request_key, None)
}

pub(crate) fn record_adopted_input(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    expected_authority_id: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<ApiResponse> {
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };

    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    // Adopted-input structural precedence (issue #728 Task 6, §4): O2 shape,
    // then O3 shape, then `data`, all run before any relationship/admission
    // check (bound vs. unbound target, exact O2 proof comparison). This
    // must hold regardless of whether the target session turns out to be
    // bound or unbound — an unbound target's malformed O2/O3/data still
    // fails closed on the structural error, not the relationship error, so
    // no runtime/store/gate work happens on a structurally invalid request.
    let supplied_binding = match parse_execution_binding_proof(&payload) {
        Ok(binding) => binding,
        Err(error) => return bound_proof_error_response(error),
    };
    let Some(adoption_value) = payload.get("requestAdoption") else {
        return request_adoption_required();
    };
    let adoption = match crate::request_adoption::parse(adoption_value) {
        Ok(adoption) => adoption,
        Err(error) => return request_adoption_error(error),
    };
    let Some(data) = payload.get("data").and_then(Value::as_str) else {
        return api_error(
            400,
            "invalid_request",
            "input payload requires string field `data`",
            None,
        );
    };
    let action_payload = json!({ "data": data });

    // Relationship/admission (§4, step 4): only a structurally valid O2 +
    // O3 + `data` request reaches this point. An unbound target is always
    // an invalid adoption location, named at `executionBinding` exactly as
    // before; a bound target must exact-match the stored proof.
    let Some(stored_binding) = session.execution_binding.as_ref() else {
        return request_adoption_invalid("executionBinding");
    };
    if let Some(path) = stored_binding.first_mismatch_path(&supplied_binding) {
        return execution_binding_mismatch(path);
    }

    if let Some(response) = adopted_input_read_resolution(
        &mut conn,
        session_id,
        &adoption,
        &supplied_binding,
        expected_authority_id,
    )? {
        return Ok(response);
    }

    adopted_input_before_gate_test_hook();
    let adoption_gate = if let Some(deadline) = deadline {
        crate::adoption_gate::AdoptionGate::acquire_until(coven_home, &adoption.key, None, deadline)
            .map_err(|error| match error {
                crate::adoption_gate::GateAcquireError::Busy => {
                    crate::adoption_resolution::ResolutionError::Busy
                }
                crate::adoption_gate::GateAcquireError::Io => {
                    crate::adoption_resolution::ResolutionError::Store
                }
            })?
    } else {
        acquire_input_adoption_gate(coven_home, &adoption.key)?
    };
    if let Some(response) = adopted_input_read_resolution(
        &mut conn,
        session_id,
        &adoption,
        &supplied_binding,
        expected_authority_id,
    )? {
        return Ok(response);
    }

    if let Err(error) = supplied_binding.validate_not_expired(UtcTime::now()) {
        return execution_binding_error(error);
    }
    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    match runtime.can_record_session_event(session_id, "input", &action_payload) {
        Some(Ok(true)) | None => {}
        Some(Ok(false)) => {
            return api_error(
                413,
                "input_too_large",
                "Input payload exceeds the daemon event writer capacity.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        Some(Err(_)) => {
            return api_error(
                500,
                "event_preflight_failed",
                "Input event capacity could not be checked.",
                None,
            );
        }
    }
    if store::session_input_handoff_fenced(&conn, session_id)? {
        return session_handoff_active_response(session_id);
    }
    adopted_input_precommit_test_hook();

    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Busy,
            );
        }
        conn.busy_timeout(remaining.min(std::time::Duration::from_secs(5)))?;
    }
    let committed = if let Some(expected) = expected_authority_id {
        store::acquire_session_input_lease_and_adopt_with_authority(
            &mut conn,
            session_id,
            &adoption,
            &supplied_binding,
            &current_timestamp(),
            Some(expected),
        )?
    } else {
        store::acquire_session_input_lease_and_adopt(
            &mut conn,
            session_id,
            &adoption,
            &supplied_binding,
            &current_timestamp(),
        )?
    };
    let (adoption_id, lease_id) = match committed {
        store::InputAdoptionResult::Adopted {
            adoption_id,
            lease_id,
        } => (adoption_id, lease_id),
        store::InputAdoptionResult::Fenced => {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )
        }
        store::InputAdoptionResult::AuthorityLost => {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )
        }
        store::InputAdoptionResult::Replay => return adopted_input_response(200, true),
        store::InputAdoptionResult::Conflict => {
            return adoption_conflict("requestAdoption.key");
        }
        store::InputAdoptionResult::NotLive => return session_not_live_response(session_id),
        store::InputAdoptionResult::HandoffFenced => {
            return session_handoff_active_response(session_id);
        }
    };
    drop(adoption_gate);

    let mut action = || {
        runtime
            .send_input(session_id, &action_payload)
            .map_err(SessionEventBoundaryError::Runtime)
    };
    let boundary = perform_direct_session_event(
        runtime,
        &conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "input",
            payload: action_payload.clone(),
            request_adoption_id: Some(&adoption_id),
        },
        &mut action,
    );
    let release = store::release_session_input_lease(&conn, &lease_id);

    match boundary {
        Ok(()) => match release {
            Ok(()) => adopted_input_response(202, false),
            Err(_) => post_adoption_error(
                500,
                "input_lease_release_failed",
                "Session input lease could not be released after adoption.",
            ),
        },
        Err(SessionEventBoundaryError::Runtime(error)) => {
            let (status, code, message) = if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                (
                    409,
                    "session_not_live",
                    "Session runtime was not live after input adoption.",
                )
            } else {
                (
                    500,
                    "send_input_failed",
                    "Session runtime input failed after adoption.",
                )
            };
            post_adoption_error(status, code, message)
        }
        Err(SessionEventBoundaryError::Coordination(_)) => post_adoption_error(
            500,
            "input_coordination_failed",
            "Session input coordination failed after adoption.",
        ),
        Err(SessionEventBoundaryError::Persistence(_)) => post_adoption_error(
            500,
            "event_persistence_failed",
            "Session input event persistence failed after adoption.",
        ),
    }
}

pub(crate) fn record_input(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let writer = runtime.registration_writer();
    let mut input = store::registration::InputConnection::open(&store_path(coven_home), writer)?;
    let conn = &mut input.conn;
    let Some(session) = store::get_session(conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    // Same structured-error pattern as `launch_session`: malformed JSON
    // or runtime send failures must NOT propagate to the accept loop
    // (that crashes the daemon process). Parse errors → 400; runtime
    // errors → 500 except for "not live" which is the dedicated 409.
    let parse_error_response = |error: anyhow::Error| {
        api_error(
            400,
            "invalid_request",
            &error.to_string(),
            Some(json!({ "sessionId": session_id })),
        )
    };

    let payload = if let Some(stored_binding) = session.execution_binding.as_ref() {
        // Bound precedence (issue #728 Task 4, §4.2): session lookup, body
        // parse, then complete exact-match proof all run before O3 rejects the
        // legacy route. This deliberately reorders the unbound flow below: a
        // malformed or mismatched bound proof still fails closed before the
        // adoption-location error.
        let payload = match parse_body(body) {
            Ok(payload) => payload,
            Err(error) => return parse_error_response(error),
        };
        match require_bound_proof(&payload, stored_binding) {
            Ok(_) => {}
            Err(error) => return bound_proof_error_response(error),
        }
        if payload.get("requestAdoption").is_some() {
            return request_adoption_invalid("requestAdoption");
        }
        return request_adoption_required();
    } else {
        // Unbound precedence is unchanged: liveness is checked before the
        // body is even parsed.
        if session.status != "running" {
            return session_not_live_response(session_id);
        }
        match parse_body(body) {
            Ok(payload) => {
                if payload.get("requestAdoption").is_some() {
                    return request_adoption_invalid("executionBinding");
                }
                payload
            }
            Err(error) => return parse_error_response(error),
        }
    };
    // Validate `data` shape here (client error) instead of letting the
    // runtime surface it as a 500. Required field, must be a string.
    if payload.get("data").and_then(Value::as_str).is_none() {
        return api_error(
            400,
            "invalid_request",
            "input payload requires string field `data`",
            Some(json!({ "sessionId": session_id })),
        );
    }
    // The only legacy input that reaches execution is unbound. Preserve its
    // payload while stripping the reserved O2 proof key as before.
    let mut action_payload = payload.clone();
    if let Value::Object(fields) = &mut action_payload {
        fields.remove("executionBinding");
    }
    match runtime.can_record_session_event(session_id, "input", &action_payload) {
        Some(Ok(true)) | None => {}
        Some(Ok(false)) => {
            return api_error(
                413,
                "input_too_large",
                "Input payload exceeds the daemon event writer capacity.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        Some(Err(error)) => return Err(error.context("failed to preflight input event")),
    }
    let lease_id = Uuid::new_v4().to_string();
    // The lease fences handoff across the action. Only its two individual
    // database writes take turns, never the send or event acknowledgement.
    let turns = writer.map(|writer| writer.turns());
    let acquired = {
        let _turn = turns.map(|gate| gate.for_connection(conn)).transpose()?;
        store::acquire_session_input_lease(conn, &lease_id, session_id, &current_timestamp())?
    };
    if !acquired {
        return api_error(
            409,
            "session_handoff_active",
            "Session input is fenced by a committed handoff takeover.",
            Some(json!({ "sessionId": session_id })),
        );
    }
    let mut action = || {
        runtime
            .send_input(session_id, &action_payload)
            .map_err(SessionEventBoundaryError::Runtime)
    };
    let result = match perform_direct_session_event(
        runtime,
        conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "input",
            payload: action_payload.clone(),
            request_adoption_id: None,
        },
        &mut action,
    ) {
        Ok(()) => json_response(202, &json!({ "ok": true, "accepted": true })),
        Err(SessionEventBoundaryError::Runtime(error)) => {
            // Match the typed sentinel from the daemon runtime instead of
            // substring-matching the error message — refactoring the prose
            // later can't accidentally route the not-live case to the
            // generic 500 path.
            if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                session_not_live_response(session_id)
            } else if error.is::<crate::daemon::EditTurnClosed>() {
                api_error(
                    409,
                    "edit_turn_closed",
                    &error.to_string(),
                    Some(json!({"sessionId":session_id})),
                )
            } else {
                api_error(
                    500,
                    "send_input_failed",
                    &error.to_string(),
                    Some(json!({ "sessionId": session_id })),
                )
            }
        }
        Err(SessionEventBoundaryError::Coordination(error))
        | Err(SessionEventBoundaryError::Persistence(error)) => Err(error),
    };
    let release = {
        let _turn = turns.and_then(|gate| gate.after_action(conn));
        store::release_session_input_lease(conn, &lease_id)
    };
    match (result, release) {
        (Ok(response), Ok(())) => {
            #[cfg(unix)]
            if let Some(writer) = writer.filter(|_| response.status == 202) {
                input.recycle(writer);
            }
            Ok(response)
        }
        (Ok(_), Err(error)) => Err(error.context("failed to release session input lease")),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(release_error)) => Err(error.context(format!(
            "failed to release session input lease: {release_error:#}"
        ))),
    }
}

fn kill_session(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };

    let parsed_payload = match parse_body(body) {
        Ok(payload) => Some(payload),
        Err(error) if session.execution_binding.is_some() => {
            return api_error(
                400,
                "invalid_request",
                &error.to_string(),
                Some(json!({ "sessionId": session_id })),
            );
        }
        Err(_) => None,
    };
    if parsed_payload
        .as_ref()
        .and_then(|payload| payload.get("requestAdoption"))
        .is_some()
    {
        return request_adoption_invalid("requestAdoption");
    }

    if let Some(stored_binding) = session.execution_binding.as_ref() {
        // Bound precedence (issue #728 Task 4, §4.3): session lookup, body
        // parse, then complete exact-match proof, run *before* the existing
        // status/external checks below. Unlike input, kill deliberately
        // does NOT reject an elapsed `expiresAt` — an exact-matching but
        // expired proof is still accepted, so a caller can always tear down
        // a session it can prove it owns.
        let payload = parsed_payload.expect("bound kill body was parsed above");
        if let Err(error) = require_bound_proof(&payload, stored_binding) {
            return bound_proof_error_response(error);
        }
    }
    // Unbound kill bodies are parsed only to reject the reserved O3 member;
    // every other body shape remains unvalidated and ignored.

    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    if session.external {
        return api_error(
            422,
            "external_session_not_killable",
            "External sessions are not managed by the daemon; use POST /sessions/<id>/complete to mark them finished.",
            Some(json!({ "sessionId": session_id })),
        );
    }

    let kill_payload = json!({ "status": "killed" });
    let mut action = || {
        runtime
            .kill_session(session_id)
            .map_err(SessionEventBoundaryError::Runtime)?;
        // Signal immediately. Drop the turn before waiting for the kill
        // event, since the event writer needs its own turn to commit.
        let _turn = runtime
            .registration_writer()
            .and_then(|writer| writer.turns().after_action(&conn));
        let now = current_timestamp();
        store::update_session_status(&conn, session_id, "killed", None, &now)
            .map_err(SessionEventBoundaryError::Coordination)
    };
    match perform_direct_session_event(
        runtime,
        &conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "kill",
            payload: kill_payload,
            request_adoption_id: None,
        },
        &mut action,
    ) {
        Ok(()) => {
            crate::coven_calls::settle_session_or_warn(coven_home, &conn, session_id, None);
            json_response(202, &json!({ "ok": true, "accepted": true }))
        }
        // Same structured-error pattern as the launch + input handlers: a
        // runtime kill failure (libc::kill returning EPERM, etc.) must
        // become a 500 response, not an Err that brings down the daemon.
        Err(SessionEventBoundaryError::Runtime(error)) => {
            if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                session_not_live_response(session_id)
            } else {
                // `{:#}` keeps the cause chain: `Display` alone prints only the
                // outermost context and drops which native wait actually failed.
                api_error(
                    500,
                    "kill_failed",
                    &format!("{error:#}"),
                    Some(json!({ "sessionId": session_id })),
                )
            }
        }
        Err(SessionEventBoundaryError::Coordination(error))
        | Err(SessionEventBoundaryError::Persistence(error)) => Err(error),
    }
}

#[derive(Debug, Clone, Serialize)]
struct CastResultDto {
    accepted: bool,
    cast_id: String,
    echo: String,
}

#[derive(Debug, Clone, Serialize)]
struct OverviewDto {
    active_familiars: u32,
    total_familiars: u32,
    open_sessions: u32,
    skills_count: u32,
    average_skill_score: u32,
    research_iterations: u32,
    last_research_delta: i32,
}

fn report_coven_calls(
    coven_home: &Path,
    filter: crate::coven_calls::CallFilter<'_>,
) -> Result<Vec<crate::coven_calls::CovenCallRecord>> {
    // Read-only, and a missing store stays missing.
    match store::open_existing_store_read_only(&store_path(coven_home)) {
        Ok(conn) => crate::coven_calls::report_calls(coven_home, conn.as_ref(), filter),
        // Closed calls stay readable from their copy. A linked running call
        // needs its session, so it needs the store.
        Err(error) => crate::coven_calls::closed_calls_in_copy(coven_home, filter)?.ok_or(error),
    }
}

fn list_sessions_response(
    coven_home: &Path,
    query: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let query = query.unwrap_or_default();
    let limit = query_param(query, "limit");
    let cursor = query_param(query, "cursor");
    let include_archived = query_param(query, "includeArchived");
    if limit.is_none() && cursor.is_none() && include_archived.is_none() {
        reap_stale_created_sessions_if_due(coven_home, pool);
        let sessions = with_read_store(pool, coven_home, |conn| store::list_sessions(conn))?;
        return json_response(200, &sessions);
    }

    let limit = match limit {
        Some(raw) => match raw.parse::<usize>() {
            Ok(limit) if (1..=store::MAX_SESSION_PAGE_LIMIT).contains(&limit) => limit,
            _ => {
                return api_error(
                    400,
                    "invalid_request",
                    "Query parameter `limit` must be an integer between 1 and 1000.",
                    Some(json!({ "limit": raw })),
                )
            }
        },
        None => store::DEFAULT_SESSION_PAGE_LIMIT,
    };
    let include_archived = match include_archived {
        Some("true") => true,
        Some("false") | None => false,
        Some(raw) => {
            return api_error(
                400,
                "invalid_request",
                "Query parameter `includeArchived` must be `true` or `false`.",
                Some(json!({ "includeArchived": raw })),
            )
        }
    };
    if let Some(cursor) = cursor {
        if let Err(error) = store::validate_session_cursor(cursor) {
            return api_error(
                400,
                "invalid_request",
                "Query parameter `cursor` is invalid.",
                Some(json!({ "cursor": cursor, "detail": error.to_string() })),
            );
        }
    }
    reap_stale_created_sessions_if_due(coven_home, pool);
    let page = with_read_store(pool, coven_home, |conn| {
        store::list_session_page(
            conn,
            store::SessionListQuery {
                limit,
                cursor,
                include_archived,
            },
        )
    })?;
    json_response(
        200,
        &SessionPageResponse {
            sessions: page.sessions,
            next_cursor: page.next_cursor,
        },
    )
}

#[cfg(test)]
fn overview_response(coven_home: &Path) -> Result<ApiResponse> {
    overview_response_with_pool(coven_home, None)
}

fn overview_response_with_pool(
    coven_home: &Path,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let (open_sessions, open_familiars) =
        with_read_store(pool, coven_home, |conn| store::open_session_summary(conn))?;

    // Dashboard semantics: a partial overview beats a 500, so unreadable
    // side sources degrade to empty. The leaf routes (/familiars, /skills,
    // /research) still report their own read errors loudly.
    let familiars = crate::cockpit_sources::read_familiars(coven_home).unwrap_or_default();
    let skills = crate::cockpit_sources::scan_skills(coven_home).unwrap_or_default();
    let research = crate::cockpit_sources::read_research(coven_home).unwrap_or_default();

    let roster: HashSet<&str> = familiars.iter().map(|f| f.id.as_str()).collect();
    let active_familiars = open_familiars
        .iter()
        .filter(|id| roster.contains(id.as_str()))
        .count() as u32;

    let average_skill_score = if skills.is_empty() {
        0
    } else {
        let sum: f64 = skills.iter().map(|s| s.score).sum();
        (sum / skills.len() as f64).round() as u32
    };

    json_response(
        200,
        &OverviewDto {
            active_familiars,
            total_familiars: familiars.len() as u32,
            open_sessions,
            skills_count: skills.len() as u32,
            average_skill_score,
            research_iterations: research.len() as u32,
            last_research_delta: research
                .last()
                .map(|row| row.delta.round() as i32)
                .unwrap_or(0),
        },
    )
}

#[derive(Debug, Clone, Serialize)]
struct CastCodeDto {
    code: &'static str,
    description: &'static str,
    #[serde(rename = "type")]
    code_type: &'static str,
}

fn cast_codes_response() -> Result<ApiResponse> {
    let codes = [
        CastCodeDto {
            code: "~?",
            description: "Status all familiars",
            code_type: "status",
        },
        CastCodeDto {
            code: "~?{familiar}",
            description: "Status of specific familiar",
            code_type: "status",
        },
        CastCodeDto {
            code: "~>{familiar}",
            description: "Switch to familiar",
            code_type: "switch",
        },
        CastCodeDto {
            code: "~delegate:{familiar}",
            description: "Delegate task to familiar",
            code_type: "delegate",
        },
        CastCodeDto {
            code: "~broadcast *",
            description: "Broadcast to all familiars",
            code_type: "broadcast",
        },
        CastCodeDto {
            code: "~^ resume",
            description: "Resume interrupted context",
            code_type: "resume",
        },
        CastCodeDto {
            code: "~<handoff",
            description: "Hand off context to target",
            code_type: "handoff",
        },
    ];
    json_response(200, &codes)
}

fn submit_cast(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let code = match required_string(&payload, "code") {
        Ok(code) => code,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let cast_id = format!("cast-{}", Uuid::new_v4().simple());
    let echo = match &target {
        Some(t) => format!("{code} → {t}"),
        None => code.clone(),
    };

    let session_id = target.as_deref().unwrap_or("__cockpit__");
    let cast_event = json!({ "cast_id": cast_id, "code": code, "target": target });
    if let Some(response) = with_write_store(runtime.store_pool(), coven_home, |conn| {
        if session_id == "__cockpit__" {
            ensure_cockpit_session(conn)?;
        } else if store::get_session(conn, session_id)?.is_none() {
            return Ok(Some(api_error(
                404,
                "session_not_found",
                "Target session was not found.",
                Some(json!({ "sessionId": session_id })),
            )?));
        }
        if target.is_some() {
            match runtime.can_record_session_event(session_id, "cast", &cast_event) {
                Some(Ok(true)) | None => {}
                Some(Ok(false)) => {
                    return Ok(Some(api_error(
                        413,
                        "cast_too_large",
                        "Cast payload exceeds the daemon event writer capacity.",
                        Some(json!({ "sessionId": session_id })),
                    )?));
                }
                Some(Err(error)) => return Err(error.context("failed to preflight cast event")),
            }
            record_direct_session_event(runtime, conn, coven_home, session_id, "cast", cast_event)?;
        } else {
            insert_event(conn, coven_home, session_id, "cast", cast_event)?;
        }
        Ok(None)
    })? {
        return Ok(response);
    }
    json_response(
        202,
        &CastResultDto {
            accepted: true,
            cast_id,
            echo,
        },
    )
}

fn ensure_cockpit_session(conn: &rusqlite::Connection) -> Result<()> {
    // INSERT OR IGNORE keeps this atomic under concurrent Unix + TCP accept
    // loops — both transports can race the first cast through this path.
    let now = current_timestamp();
    let record = store::SessionRecord {
        id: "__cockpit__".into(),
        project_root: "(cockpit)".into(),
        harness: "cockpit".into(),
        title: "Cockpit Cast Codes".into(),
        status: "idle".into(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session_if_absent(conn, &record)?;
    Ok(())
}

fn session_not_live_response(session_id: &str) -> Result<ApiResponse> {
    api_error(
        409,
        "session_not_live",
        "Session is not live.",
        Some(json!({ "sessionId": session_id })),
    )
}

#[cfg(test)]
fn list_session_events(coven_home: &Path, session_id: &str, query: &str) -> Result<ApiResponse> {
    list_session_events_with_pool(coven_home, session_id, query, None)
}

fn list_session_events_with_pool(
    coven_home: &Path,
    session_id: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let after_seq = match query_param(query, "afterSeq") {
        Some(v) => match v.parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return api_error(
                    400,
                    "invalid_request",
                    "afterSeq must be an integer.",
                    Some(json!({ "afterSeq": v })),
                );
            }
        },
        None => None,
    };
    let after_event_id = query_param(query, "afterEventId").map(str::to_string);
    let limit = match query_param(query, "limit") {
        Some(v) => match v.parse::<i64>() {
            Ok(n) => Some(n.clamp(1, MAX_EVENTS_LIMIT)),
            Err(_) => {
                return api_error(
                    400,
                    "invalid_request",
                    "limit must be an integer.",
                    Some(json!({ "limit": v })),
                );
            }
        },
        None => None,
    };
    let requested_limit = limit
        .map(|limit| usize::try_from(limit).context("validated events limit was not representable"))
        .transpose()?;
    let opts = store::EventsQueryOptions {
        after_seq,
        after_event_id,
        limit: None,
    };

    let execute_page = |conn: &mut rusqlite::Connection,
                        turn: Option<parking_lot::FairMutexGuard<'static, ()>>|
     -> Result<ApiResponse> {
        if store::get_session(conn, session_id)?.is_none() {
            return api_error(
                404,
                "session_not_found",
                "Session was not found.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        drop(turn);
        let transaction = conn
            .transaction()
            .context("failed to start bounded event page read")?;
        let initial_after_rowid =
            store::resolve_event_after_rowid(&transaction, session_id, &opts)?;
        let (response, _) = bounded_events_response_from_source(
            requested_limit,
            initial_after_rowid,
            |after_rowid, candidate_limit| {
                store::list_event_candidates(&transaction, session_id, after_rowid, candidate_limit)
            },
            |seq| store::get_event_by_seq(&transaction, session_id, seq),
        )?;
        transaction
            .commit()
            .context("failed to finish bounded event page read")?;
        Ok(response)
    };

    if let Some(pool) = pool {
        return pool.with_read_connection(&store_path(coven_home), |conn| execute_page(conn, None));
    }

    // SQLite loads the schema on the first lookup. When many launches poll
    // together without a warm daemon pool, competing cold readers can delay
    // both that lookup and the event writer. Take turns only through the first
    // query, never across the page transaction. If an opener stalls, fall back
    // to independent reads after a bounded wait.
    static READER_START: parking_lot::FairMutex<()> = parking_lot::FairMutex::new(());
    let turn = READER_START.try_lock_for(std::time::Duration::from_millis(500));
    let mut conn = store::open_event_page(&store_path(coven_home))?;
    execute_page(&mut conn, turn)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct BoundedEventsResponseStats {
    candidate_batches: usize,
    candidates_examined: usize,
    events_loaded: usize,
    peak_candidate_batch: usize,
    peak_loaded_event_bytes: usize,
}

fn bounded_events_response_from_source<FCandidates, FLoad>(
    requested_limit: Option<usize>,
    initial_after_rowid: Option<i64>,
    mut candidates_after: FCandidates,
    mut load_event: FLoad,
) -> Result<(ApiResponse, BoundedEventsResponseStats)>
where
    FCandidates: FnMut(Option<i64>, usize) -> Result<store::EventCandidatePage>,
    FLoad: FnMut(i64) -> Result<Option<store::EventRecord>>,
{
    const EVENTS_PREFIX: &str = r#"{"events":["#;

    let max_body_bytes = coven_client::MAX_RESPONSE_BODY_BYTES.saturating_sub(1);
    let mut stats = BoundedEventsResponseStats::default();
    let mut events_json = String::new();
    let mut accepted = 0_usize;
    let mut scan_after = initial_after_rowid;
    let mut last_seq = None;
    let mut has_more = false;

    'candidate_pages: loop {
        let candidate_limit = requested_limit
            .map(|limit| limit.saturating_sub(accepted).saturating_add(1))
            .unwrap_or(EVENT_CANDIDATE_BATCH_LIMIT)
            .clamp(1, EVENT_CANDIDATE_BATCH_LIMIT);
        let page = candidates_after(scan_after, candidate_limit)?;
        stats.candidate_batches = stats.candidate_batches.saturating_add(1);
        stats.peak_candidate_batch = stats.peak_candidate_batch.max(page.candidates.len());
        if page.candidates.is_empty() {
            break;
        }
        let source_exhausted = page.candidates.len() < candidate_limit;

        for candidate in page.candidates {
            stats.candidates_examined = stats.candidates_examined.saturating_add(1);
            if requested_limit.is_some_and(|limit| accepted >= limit) {
                has_more = true;
                break 'candidate_pages;
            }
            if candidate.allocation_bytes > MAX_EVENT_CANDIDATE_BYTES {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }

            let separator_bytes = usize::from(accepted > 0);
            let fixed_bytes = EVENTS_PREFIX
                .len()
                .saturating_add(events_json.len())
                .saturating_add(separator_bytes)
                .saturating_add(events_response_tail(Some(candidate.seq), false).len());
            let event_json_budget = max_body_bytes.saturating_sub(fixed_bytes);
            if candidate
                .encoded_lower_bound_bytes
                .is_some_and(|lower_bound| lower_bound > event_json_budget)
            {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }

            let event = load_event(candidate.seq)?.with_context(|| {
                format!(
                    "event {} disappeared from the bounded event read snapshot",
                    candidate.seq
                )
            })?;
            let loaded_bytes = event_record_allocation_bytes(&event)?;
            stats.events_loaded = stats.events_loaded.saturating_add(1);
            stats.peak_loaded_event_bytes = stats.peak_loaded_event_bytes.max(loaded_bytes);
            if loaded_bytes > MAX_EVENT_CANDIDATE_BYTES {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }
            let Some(encoded_event) = serialize_event_with_limit(&event, event_json_budget)? else {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            };
            if accepted > 0 {
                events_json.push(',');
            }
            events_json.push_str(&encoded_event);
            accepted += 1;
            last_seq = Some(candidate.seq);
            scan_after = Some(candidate.seq);
        }

        if source_exhausted {
            break;
        }
    }

    let mut body = String::with_capacity(
        EVENTS_PREFIX.len() + events_json.len() + events_response_tail(last_seq, has_more).len(),
    );
    body.push_str(EVENTS_PREFIX);
    body.push_str(&events_json);
    body.push_str(&events_response_tail(last_seq, has_more));
    debug_assert!(body.len() < coven_client::MAX_RESPONSE_BODY_BYTES);
    Ok((ApiResponse::json_body(200, body), stats))
}

fn events_response_tail(last_seq: Option<i64>, has_more: bool) -> String {
    match last_seq {
        Some(seq) => format!(r#"],"nextCursor":{{"afterSeq":{seq}}},"hasMore":{has_more}}}"#),
        None => format!(r#"],"nextCursor":null,"hasMore":{has_more}}}"#),
    }
}

fn event_record_allocation_bytes(event: &store::EventRecord) -> Result<usize> {
    [
        event.id.len(),
        event.session_id.len(),
        event.kind.len(),
        event.payload_json.len(),
        event.created_at.len(),
    ]
    .into_iter()
    .try_fold(0_usize, |total, field| {
        total
            .checked_add(field)
            .context("loaded event allocation size overflowed")
    })
}

struct LimitedJsonWriter {
    bytes: Vec<u8>,
    limit: usize,
    exceeded: bool,
}

impl LimitedJsonWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(64 * 1024)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for LimitedJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "event exceeded encoded response budget",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serialize_event_with_limit(
    event: &store::EventRecord,
    limit: usize,
) -> Result<Option<String>> {
    let mut writer = LimitedJsonWriter::new(limit);
    if let Err(error) = serde_json::to_writer(&mut writer, event) {
        if writer.exceeded {
            return Ok(None);
        }
        return Err(error).context("failed to serialize events API response");
    }
    String::from_utf8(writer.bytes)
        .map(Some)
        .context("serialized event response was not UTF-8")
}

fn oversized_event_response(candidate: &store::EventCandidate) -> Result<ApiResponse> {
    let details = match candidate.event_id.as_deref() {
        Some(event_id) => json!({ "eventId": event_id, "seq": candidate.seq }),
        None => json!({ "seq": candidate.seq }),
    };
    api_error(
        413,
        "event_response_too_large",
        "The next event is too large for the daemon transport response limit.",
        Some(details),
    )
}

#[derive(Debug, Clone, Serialize)]
struct LogLineDto {
    ts: String,
    level: &'static str,
    message: String,
}

fn list_session_log(
    coven_home: &Path,
    session_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let events = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        let opts = store::EventsQueryOptions::default();
        Ok(Some(store::list_events_with_options(
            conn, session_id, &opts,
        )?))
    })?;
    let Some(events) = events else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    let lines: Vec<LogLineDto> = events.into_iter().map(event_to_log_line).collect();
    json_response(200, &lines)
}

fn get_session_artifact(
    coven_home: &Path,
    path: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let Some(rest) = path.strip_prefix("/sessions/") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let Some((session_id, artifact_id)) = rest.split_once("/artifacts/") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    if query_param(query, "raw") != Some("1") {
        return api_error(
            400,
            "raw_artifact_requires_raw_flag",
            "Raw artifact retrieval requires raw=1.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }
    let config = privacy::load_config(coven_home).unwrap_or_default();
    if !config.persist_raw_artifacts {
        return api_error(
            403,
            "raw_artifacts_disabled",
            "Raw artifact persistence is not enabled.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }

    let lookup = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store::get_sensitive_artifact(
            conn,
            session_id,
            artifact_id,
        )?))
    })?;
    let Some(maybe_artifact) = lookup else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    let Some(artifact) = maybe_artifact else {
        return api_error(
            404,
            "artifact_not_found",
            "Sensitive artifact was not found.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    };
    if artifact.expires_at <= current_timestamp() {
        return api_error(
            404,
            "artifact_expired",
            "Sensitive artifact has expired.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }
    let plaintext = SensitiveArtifactStore::load(coven_home)?.decrypt(
        session_id,
        &artifact.event_id,
        &artifact.kind,
        &store::artifact_payload(&artifact),
    )?;
    let payload = serde_json::from_slice::<Value>(&plaintext)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&plaintext).into_owned()));
    json_response(
        200,
        &json!({
            "sessionId": session_id,
            "artifactId": artifact.id,
            "eventId": artifact.event_id,
            "kind": artifact.kind,
            "payload": payload,
        }),
    )
}

fn event_to_log_line(event: store::EventRecord) -> LogLineDto {
    let payload: Value = serde_json::from_str(&event.payload_json).unwrap_or(Value::Null);
    let preview = payload_preview(&payload);
    let (level, message) = match event.kind.as_str() {
        "input" => ("info", format!("> {preview}")),
        "output" => ("info", preview),
        "tool_call" => ("tool", preview),
        "error" => ("error", preview),
        other => ("info", format!("{other}: {preview}")),
    };
    LogLineDto {
        ts: event.created_at,
        level,
        message,
    }
}

fn payload_preview(payload: &Value) -> String {
    privacy::payload_preview(payload, 240)
}

fn insert_event(
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    insert_event_with_adoption(conn, coven_home, session_id, kind, payload, None)
}

fn insert_event_with_adoption(
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
    request_adoption_id: Option<&str>,
) -> Result<()> {
    store::insert_event_with_privacy_and_adoption(
        conn,
        coven_home,
        &store::EventRecord {
            // seq is populated by SQLite's rowid on insertion; the 0 here is a
            // placeholder that the INSERT statement ignores.
            seq: 0,
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            payload_json: serde_json::to_string(&payload)
                .context("failed to serialize event payload")?,
            created_at: current_timestamp(),
        },
        request_adoption_id,
    )
}

fn record_direct_session_event(
    runtime: &dyn SessionRuntime,
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    match runtime.record_session_event(session_id, kind, &payload) {
        Some(result) => result,
        None => insert_event(conn, coven_home, session_id, kind, payload),
    }
}

struct DirectSessionEvent<'a> {
    session_id: &'a str,
    kind: &'a str,
    payload: Value,
    request_adoption_id: Option<&'a str>,
}

fn perform_direct_session_event(
    runtime: &dyn SessionRuntime,
    conn: &rusqlite::Connection,
    coven_home: &Path,
    event: DirectSessionEvent<'_>,
    action: &mut dyn FnMut() -> SessionEventBoundaryResult,
) -> SessionEventBoundaryResult {
    let DirectSessionEvent {
        session_id,
        kind,
        payload,
        request_adoption_id,
    } = event;
    match runtime.with_session_event_boundary(
        session_id,
        kind,
        &payload,
        request_adoption_id,
        action,
    ) {
        Some(result) => result,
        None => {
            action()?;
            insert_event_with_adoption(
                conn,
                coven_home,
                session_id,
                kind,
                payload,
                request_adoption_id,
            )
            .map_err(SessionEventBoundaryError::Persistence)
        }
    }
}

fn update_familiar_icon(
    coven_home: &Path,
    familiar_id: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    // Accept `{ "icon": "ph:cat-fill" }`, `{ "icon": "🐈" }`, `{ "icon": null }`,
    // or an empty body `{}` (treated as null → clear). Reject any non-string,
    // non-null `icon` value so a typo doesn't silently write `[1,2,3]`.
    let icon: Option<String> = match payload.get("icon") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => {
            return api_error(
                400,
                "invalid_request",
                "Field `icon` must be a string or null.",
                None,
            );
        }
    };
    let outcome =
        crate::cockpit_sources::write_familiar_icon(coven_home, familiar_id, icon.as_deref())?;
    use crate::cockpit_sources::WriteFamiliarIconOutcome;
    match outcome {
        WriteFamiliarIconOutcome::Updated => json_response(
            200,
            &json!({ "ok": true, "action": "updated", "id": familiar_id }),
        ),
        WriteFamiliarIconOutcome::Cleared => json_response(
            200,
            &json!({ "ok": true, "action": "cleared", "id": familiar_id }),
        ),
        WriteFamiliarIconOutcome::NotFound => api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        ),
    }
}

/// Convert a typed Ward edit-budget failure into the stable API error shape.
fn ward_apply_too_large_response(
    limit: &crate::ward::WardEditBudgetFailure,
) -> Result<ApiResponse> {
    use crate::ward::WardEditBudgetFailure;

    let (message, details) = match limit {
        WardEditBudgetFailure::BatchEditCount {
            attempted_edits,
            max_edits,
        } => (
            "The Ward apply contains too many edits. Split it into smaller \
             batches before retrying."
                .to_owned(),
            json!({
                "limit": "directBatchEdits",
                "attemptedEdits": attempted_edits,
                "maxEdits": max_edits,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes,
            max_bytes,
        } => (
            "The stored Ward proposal envelope is too large to inspect safely.".to_owned(),
            json!({
                "limit": "proposalEnvelopeBytes",
                "attemptedBytes": attempted_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::ExistingBeforeImage {
            target,
            observed_bytes,
            max_bytes,
        } => (
            format!(
                "Existing target `{target}` is too large for a Ward apply. \
                 Shrink or archive it before retrying."
            ),
            json!({
                "limit": "existingBeforeImageBytes",
                "target": target,
                "observedBytes": observed_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
        WardEditBudgetFailure::BatchRetainedMemory {
            attempted_bytes,
            max_bytes,
        } => (
            "The Ward apply would retain too much proposed or existing file \
             content. Split it into smaller batches before retrying."
                .to_owned(),
            json!({
                "limit": "directBatchRetainedBytes",
                "attemptedBytes": attempted_bytes,
                "maxBytes": max_bytes,
                "writeApplied": false,
            }),
        ),
    };
    api_error(413, "ward_apply_too_large", &message, Some(details))
}

fn proposal_quota_exceeded_response(
    limit: &crate::proposal_store::ProposalQuotaExceeded,
) -> Result<ApiResponse> {
    let details = match limit {
        crate::proposal_store::ProposalQuotaExceeded::Count {
            current_count,
            attempted_count,
            max_count,
        } => json!({
            "limit": "pendingProposalCount",
            "currentCount": current_count,
            "attemptedCount": attempted_count,
            "maxCount": max_count,
            "writeApplied": false,
            "retrySafe": true,
        }),
        crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes,
            incoming_bytes,
            attempted_bytes,
            max_bytes,
        } => json!({
            "limit": "pendingProposalBytes",
            "currentBytes": current_bytes,
            "incomingBytes": incoming_bytes,
            "attemptedBytes": attempted_bytes,
            "maxBytes": max_bytes,
            "writeApplied": false,
            "retrySafe": true,
        }),
    };
    api_error(
        413,
        "proposal_quota_exceeded",
        "The global pending Ward proposal quota is full. Decide, expire, or remove an existing \
         proposal before retrying.",
        Some(details),
    )
}

fn ward_audit_capacity_exceeded_response(
    limit: &store::WardAuditCapacityExceeded,
    write_applied: Option<bool>,
) -> Result<ApiResponse> {
    api_error(
        507,
        "ward_audit_capacity_exceeded",
        "The append-only Ward audit ledger has no durable capacity for this operation. \
         Export and archive the store, then increase the operator-controlled capacity \
         before retrying.",
        Some(json!({
            "resource": limit.resource.as_str(),
            "limitBytes": limit.limit_bytes,
            "usedBytes": limit.used_bytes,
            "requiredBytes": limit.required_bytes,
            "availableBytes": limit.available_bytes(),
            "writeApplied": write_applied,
            "retrySafe": write_applied == Some(false),
        })),
    )
}

fn proposal_audit_persist_failed_response(
    proposal_id: &str,
    report: &ward::ApplyReport,
    error: &anyhow::Error,
) -> Result<ApiResponse> {
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    json_response(
        500,
        &json!({
            "error": {
                "code": "audit_persist_failed",
                "message": format!(
                    "The approved proposal write was applied but the audit ledger \
                     could not be finalized: {error:#}"
                ),
                "details": {
                    "proposalId": proposal_id,
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

fn approved_apply_failed_response(
    proposal_id: &str,
    error: &anyhow::Error,
    failure: &ward::ApprovedApplyFailure,
    recovery: bool,
) -> Result<ApiResponse> {
    match failure {
        ward::ApprovedApplyFailure::NoWrite if recovery => api_error(
            500,
            "ward_apply_ambiguous",
            &format!(
                "The Ward could not resume the approved proposal and the prior write state \
                 remains unknown: {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": Value::Null,
                "retrySafe": false,
                "targets": [],
            })),
        ),
        ward::ApprovedApplyFailure::NoWrite | ward::ApprovedApplyFailure::RolledBack => api_error(
            500,
            "ward_apply_failed",
            &format!("The Ward could not apply the approved proposal; no write remains: {error:#}"),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": false,
                "retrySafe": true,
            })),
        ),
        ward::ApprovedApplyFailure::RolledBackCleanupFailed { targets } => api_error(
            500,
            "ward_apply_rollback_cleanup_failed",
            &format!(
                "The Ward rolled back the approved proposal but could not remove every \
                 temporary staging or backup artifact: {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": false,
                "retrySafe": false,
                "targets": targets,
            })),
        ),
        ward::ApprovedApplyFailure::Ambiguous { targets } => api_error(
            500,
            "ward_apply_ambiguous",
            &format!(
                "The Ward could not prove that the approved proposal was fully rolled back: \
                 {error:#}"
            ),
            Some(json!({
                "proposalId": proposal_id,
                "writeApplied": Value::Null,
                "retrySafe": false,
                "targets": targets,
            })),
        ),
        ward::ApprovedApplyFailure::Applied(_) => {
            anyhow::bail!("applied Ward failure must continue through proposal audit finalization")
        }
    }
}

fn approved_apply_cleanup_failed_response(
    proposal_id: &str,
    report: &ward::ApplyReport,
    error: &str,
) -> Result<ApiResponse> {
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    json_response(
        500,
        &json!({
            "error": {
                "code": "ward_apply_cleanup_failed",
                "message": format!(
                    "The approved proposal write was applied and audited, but temporary backup \
                     cleanup failed: {error}"
                ),
                "details": {
                    "proposalId": proposal_id,
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

fn direct_audit_persist_failed_response(
    changes: &[Value],
    error: &anyhow::Error,
) -> Result<ApiResponse> {
    json_response(
        500,
        &json!({
            "error": {
                "code": "audit_persist_failed",
                "message": format!(
                    "The file write was applied but the audit ledger \
                     could not be updated: {error:#}"
                ),
                "details": {
                    "writeApplied": true,
                    "retrySafe": false,
                },
            },
            "changes": changes,
        }),
    )
}

fn direct_ward_audit_reservation_bytes(
    conn: &rusqlite::Connection,
    body_bytes: usize,
    edit_count: usize,
) -> Result<u64> {
    let row_count = edit_count
        .checked_mul(2)
        .and_then(|count| count.checked_add(1))
        .context("Ward audit row reservation overflowed")?;
    store::ward_audit_reservation_bytes(
        conn,
        row_count,
        u64::try_from(body_bytes).context("Ward request body length overflowed")?,
    )
}

fn proposal_decision_audit_reservation_bytes(
    conn: &rusqlite::Connection,
    decision: &str,
) -> Result<u64> {
    if decision == "reject" {
        return store::ward_audit_reservation_bytes(conn, 2, PROPOSAL_ENVELOPE_SYNTAX_MAX_BYTES);
    }
    let row_count = ward::WARD_EDIT_MAX_COUNT
        .checked_mul(2)
        .and_then(|count| count.checked_add(3))
        .context("proposal decision audit row reservation overflowed")?;
    let variable_payload = ward::WARD_RETAINED_CONTENT_MAX_BYTES
        .checked_mul(3)
        .and_then(|bytes| bytes.checked_add(PROPOSAL_ENVELOPE_SYNTAX_MAX_BYTES))
        .context("proposal decision audit byte reservation overflowed")?;
    store::ward_audit_reservation_bytes(conn, row_count, variable_payload)
}

fn proposal_decision_reservation_purpose(
    decision: &str,
    expired: bool,
    decision_actor: Option<&str>,
) -> &'static str {
    if expired {
        "proposal-expiry"
    } else {
        match (decision, decision_actor) {
            ("approve", Some(OWNER_LOCAL_DECISION_ACTOR)) => "proposal-approval-owner-local",
            ("reject", Some(OWNER_LOCAL_DECISION_ACTOR)) => "proposal-rejection-owner-local",
            ("approve", _) => "proposal-approval-automatic",
            ("reject", _) => "proposal-rejection-automatic",
            _ => "proposal-decision-invalid",
        }
    }
}

fn protected_proposal_targets(
    adjudication: &ward::Outcome,
    ward: &ward::Ward,
) -> Result<Vec<String>> {
    let control_key = ward::portable_surface_key(ward::WARD_CONFIG_FILE);
    let materialized_control_key = match ward.materialize(ward::WARD_CONFIG_FILE) {
        Ok(target) => Some(ward::portable_surface_key(&target)),
        // An external config cannot be a materialized in-home write target;
        // Gate 2 still blocks attempts through its declared symlink.
        Err(ward::BlockReason::SymlinkEscape) => None,
        Err(reason) => anyhow::bail!("cannot materialize the active Ward control file: {reason}"),
    };
    Ok(adjudication
        .decisions
        .iter()
        .filter(|decision| {
            if matches!(
                decision.verdict,
                ward::Verdict::Blocked {
                    reason: ward::BlockReason::TraversalEscape
                        | ward::BlockReason::SymlinkEscape
                        | ward::BlockReason::Unresolvable { .. }
                }
            ) {
                return false;
            }
            let protected_surface = decision.tier == ward::Tier::Protected
                || ward.declares_protected_target(&decision.target);
            let resolved_key = ward::portable_surface_key(&decision.resolved);
            let declared_control =
                ward::lexical_join(Path::new(""), &decision.target).is_some_and(|target| {
                    ward::portable_surface_key(&target.to_string_lossy()) == control_key
                });
            let ward_control_surface = declared_control
                || resolved_key == control_key
                || materialized_control_key.as_ref() == Some(&resolved_key);
            protected_surface || ward_control_surface
        })
        .map(|decision| decision.resolved.clone())
        .collect())
}

/// `POST /familiars/{id}/edits` — the Ward-enforced write path into a familiar
/// home.
///
/// The transport bounds initial JSON parsing (1 MiB over TCP, 4 MiB over the
/// local socket/pipe). Immediately after body extraction, this handler checks
/// the borrowed edit count and proposed byte total before allocating
/// `FileEdit`s, cloning content, running Ward/Gate 2, opening the gate store, or
/// staging a proposal.
///
/// Request body:
///
/// ```json
/// {
///   "edits": [{ "target": "notes/today.md", "contents": "..." }],
///   "principalKeyFingerprint": "optional-signing-key-fingerprint"
/// }
/// ```
///
/// `principalKeyFingerprint` is retained for wire compatibility but never
/// upgrades this proposal endpoint into Tier-0 write authority.
///
/// Responses: `200` applied (with Gate 4 audit records), `202` held for
/// Gate 3 coherence review (nothing written), `403` refused (nothing
/// written), `409` no ward.toml, `413` over the shared Ward edit budget.
fn apply_familiar_edits(
    coven_home: &Path,
    familiar_id: &str,
    body: Option<&str>,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    use crate::ward;

    checkpoint(Phase::Intake);
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };

    let Some(raw_edits) = payload.get("edits").and_then(Value::as_array) else {
        return api_error(
            400,
            "invalid_request",
            "Field `edits` must be an array of { target, contents } objects.",
            None,
        );
    };
    if raw_edits.is_empty() {
        return api_error(
            400,
            "invalid_request",
            "Field `edits` must not be empty.",
            None,
        );
    }
    // The transport has already bounded the raw JSON body to at most 4 MiB
    // (1 MiB over TCP). From this point onward, reject attacker-controlled
    // fan-out before any Ward evaluation, capacity derived from edit count,
    // content clone, gate-store access, or proposal staging can amplify that
    // bounded parse.
    let mut edit_budget = match ward::WardEditBudget::for_edit_count(raw_edits.len()) {
        Ok(budget) => budget,
        Err(error) => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("WardEditBudget::for_edit_count returns a typed budget failure");
            return ward_apply_too_large_response(limit);
        }
    };
    for (index, edit) in raw_edits.iter().enumerate() {
        let (Some(_target), Some(contents)) = (
            edit.get("target").and_then(Value::as_str),
            edit.get("contents").and_then(Value::as_str),
        ) else {
            return api_error(
                400,
                "invalid_request",
                "Each edit must carry string `target` and `contents` fields.",
                Some(json!({ "index": index })),
            );
        };
        if let Err(error) = edit_budget.reserve_proposed_content(contents.as_bytes()) {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("reserving Ward proposed content returns a typed budget failure");
            return ward_apply_too_large_response(limit);
        }
    }
    let mut edits = Vec::with_capacity(raw_edits.len());
    for edit in raw_edits {
        let target = edit
            .get("target")
            .and_then(Value::as_str)
            .expect("raw Ward edit shape was validated before allocation");
        let contents = edit
            .get("contents")
            .and_then(Value::as_str)
            .expect("raw Ward edit shape was validated before allocation");
        edits.push(ward::FileEdit::new(target, contents.to_owned()));
    }

    let authorization = match payload.get("principalKeyFingerprint") {
        None | Some(Value::Null) => ward::Authorization::unsigned(),
        Some(Value::String(fingerprint)) => ward::Authorization::signed_by(fingerprint.clone()),
        Some(_) => {
            return api_error(
                400,
                "invalid_request",
                "Field `principalKeyFingerprint` must be a string or null.",
                None,
            );
        }
    };

    maybe_probe_direct_apply_lock(coven_home, familiar_id);
    checkpoint(Phase::LockWait);
    let _direct_apply_guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    checkpoint(Phase::LockAcquired);
    let fresh_id = if let Some(reference) = payload.get("freshIntakeFor") {
        if !authority.allows_ward_proposal_access() {
            return api_error(
                403,
                "transport_forbidden",
                "Fresh proposal intake requires owner-local IPC.",
                None,
            );
        }
        match window_recovery::fresh_intake(
            coven_home,
            familiar_id,
            reference,
            &edits,
            &authorization,
        )? {
            window_recovery::FreshIntake::Stage(id) => Some(id),
            window_recovery::FreshIntake::Respond(response) => return Ok(response),
        }
    } else {
        None
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, familiar_id);
    let config = match ward::WardConfig::load(&workspace) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return api_error(
                409,
                "ward_not_configured",
                "This familiar has no ward.toml; the daemon refuses unwarded writes \
                 into a familiar home. Declare the familiar's surface in ward.toml first.",
                Some(json!({
                    "id": familiar_id,
                    "workspace": workspace.display().to_string(),
                })),
            );
        }
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };
    let ward = match ward::Ward::new(&workspace, config.clone()) {
        Ok(ward) => ward,
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };

    // Resolve and classify every target before opening the store or publishing
    // a proposal. Tier-0 writes require a distinct daemon-owned authority
    // operation; client-supplied fingerprint text is not such authority.
    let proposal = ward::Proposal {
        targets: edits.iter().map(|e| e.target.clone()).collect(),
        authorization: authorization.clone(),
    };
    let admission = match ward.admit_direct(&proposal) {
        Ok(admission) => admission,
        Err(error) => {
            // Classify only the refusal; a failed admission is never retried
            // or converted into permission to stage or apply.
            let refused = ward.evaluate(&proposal);
            let reason = match crate::output_format_auto::intercepts(
                &workspace,
                &config,
                &refused.decisions,
            ) {
                Ok(false) => return Err(error),
                Ok(true) => format!("{error:#}"),
                Err(routing_error) => format!("{routing_error:#}"),
            };
            return api_error(
                409,
                "scheduled_publication_invalid",
                "Output-format routing could not establish a supported target.",
                Some(json!({ "reason": reason })),
            );
        }
    };
    let adjudication = &admission.outcome;
    let protected_targets = protected_proposal_targets(adjudication, &ward)?;
    if !protected_targets.is_empty() {
        let store_path = store_path(coven_home);
        let conn = store::open_store(&store_path)?;
        let refusal_now = crate::threads_clock::now(coven_home)?;
        let state = crate::threads_gate::build_weave_state_at(
            &conn,
            familiar_id,
            &workspace,
            &config,
            &protected_targets,
            false,
            refusal_now,
        )?;
        let proposal_id = Uuid::new_v4().to_string();
        let payload_bytes = serde_json::to_vec(&protected_targets)?
            .len()
            .checked_add(familiar_id.len())
            .context("protected refusal audit payload overflowed")?;
        let required_bytes = store::ward_audit_reservation_bytes(
            &conn,
            1,
            u64::try_from(payload_bytes).context("protected refusal audit payload overflowed")?,
        )?;
        let reservation = match store::WardAuditReservation::acquire(
            &conn,
            &store_path,
            format!("protected-refusal:{proposal_id}"),
            "protected-proposal-refusal",
            required_bytes,
        ) {
            Ok(reservation) => reservation,
            Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                let limit = store::ward_audit_capacity_failure(&error)
                    .expect("guard established a typed Ward audit capacity failure");
                return ward_audit_capacity_exceeded_response(limit, Some(false));
            }
            Err(error) => return Err(error),
        };
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id: &proposal_id,
                familiar_id,
                weave_hash: state.weave.weave_hash(),
                approver: None,
                files_touched: &protected_targets,
                decision: "protected-target-not-proposable",
                approval_rationale: None,
                approval_path_label: "human_review",
                window_close: None,
                channel: coven_threads_core::Channel::Mutation,
            },
            refusal_now,
        )?;
        reservation.finish()?;
        return api_error(
            403,
            "protected_proposal_forbidden",
            "Tier-0 protected surfaces and Ward control files cannot be changed through the proposal endpoint.",
            Some(json!({ "targets": protected_targets })),
        );
    }
    // A proposal with any Blocked target (traversal/symlink escape or case
    // collision) is refused as a unit before any staging or write.
    if adjudication.is_blocked() {
        let report = ward.apply_admitted(&edits, &authorization, &admission, None)?;
        let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
        return api_error(
            403,
            "ward_refused",
            "The Ward refused the proposal; nothing was written.",
            Some(json!({ "changes": changes })),
        );
    }
    // Count and proposed-content budgets have already bounded this allocation;
    // now reject aliases that converge on the same Gate-2 surface.
    let mut resolved_targets = HashSet::with_capacity(adjudication.decisions.len());
    if let Some(duplicate) = adjudication
        .decisions
        .iter()
        .find(|decision| !resolved_targets.insert(ward::portable_surface_key(&decision.resolved)))
    {
        return api_error(
            400,
            "invalid_request",
            "Each edit must resolve to a unique familiar surface.",
            Some(json!({
                "resolved": duplicate.resolved.as_str(),
                "target": duplicate.target.as_str(),
            })),
        );
    }
    let store_path = store_path(coven_home);
    checkpoint(Phase::StoreOpen);
    let conn = store::open_store(&store_path)?;
    checkpoint(Phase::StoreReady);
    checkpoint(Phase::ReservationBegin);
    let reservation_bytes = direct_ward_audit_reservation_bytes(
        &conn,
        body.map(str::len).unwrap_or_default(),
        edits.len(),
    )?;
    let mut audit_reservation = match store::WardAuditReservation::acquire(
        &conn,
        &store_path,
        format!("direct:{}", Uuid::new_v4()),
        "direct-ward-apply",
        reservation_bytes,
    ) {
        Ok(reservation) => reservation,
        Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
            let limit = store::ward_audit_capacity_failure(&error)
                .expect("guard established a typed Ward audit capacity failure");
            return ward_audit_capacity_exceeded_response(limit, Some(false));
        }
        Err(error) => return Err(error),
    };
    checkpoint(Phase::ReservationReady);
    let gate_report = match crate::threads_gate::gate_protected_edits(
        audit_reservation.connection(),
        &crate::threads_gate::GateRequest {
            coven_home,
            familiar_id,
            workspace: &workspace,
            config: &config,
            edits: &edits,
            gated_targets: &[],
            authorization: &authorization,
        },
    ) {
        Ok(report) => report,
        Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
            let limit = crate::proposal_store::quota_failure(&error)
                .expect("guard established a typed pending proposal quota failure");
            audit_reservation.finish()?;
            return proposal_quota_exceeded_response(limit);
        }
        Err(error) => {
            // Fail closed: a gate that cannot run is a refusal, never a
            // pass-through (RFC-0001 §5.4 Gate 4).
            return api_error(
                500,
                "threads_gate_unavailable",
                &format!("The authority gate could not adjudicate the proposal: {error:#}"),
                None,
            );
        }
    };
    checkpoint(Phase::GateReady);
    match &gate_report.outcome {
        crate::threads_gate::GateOutcome::Rejected => {
            audit_reservation.finish()?;
            return api_error(
                403,
                "ward_refused",
                "The authority gate rejected the proposal; nothing was written.",
                Some(json!({ "threadsGate": gate_report.to_json() })),
            );
        }
        crate::threads_gate::GateOutcome::Staged { .. } => {
            // §5 DegradeToProposal: staged at ~/.coven/pending/, principal
            // notified via the pending file + audit ledger; no write happens.
            audit_reservation.finish()?;
            return json_response(
                202,
                &json!({
                    "ok": true,
                    "disposition": "staged",
                    "threadsGate": gate_report.to_json(),
                }),
            );
        }
        crate::threads_gate::GateOutcome::Permitted => {}
    }

    let intercept_output_format =
        match crate::output_format_auto::intercepts(&workspace, &config, &adjudication.decisions) {
            Ok(intercepted) => intercepted,
            Err(error) => {
                audit_reservation.finish()?;
                return api_error(
                    409,
                    "scheduled_publication_invalid",
                    "Output-format routing could not establish a supported target.",
                    Some(json!({"reason": format!("{error:#}")})),
                );
            }
        };
    if intercept_output_format {
        if edits.len() != 1 {
            audit_reservation.finish()?;
            return api_error(
                409,
                "scheduled_publication_invalid",
                "Configured output-format proposals require exactly one replacement.",
                None,
            );
        }
        let staged_edits: Vec<_> = adjudication
            .decisions
            .iter()
            .zip(&edits)
            .map(|(decision, edit)| {
                ward::FileEdit::new(&decision.resolved, edit.new_contents.clone())
            })
            .collect();
        let staged = match crate::threads_gate::stage_coherence_proposal(
            &mut audit_reservation,
            coven_home,
            &staged_edits,
            crate::threads_gate::StagingProbeContext {
                familiar_id,
                workspace: &workspace,
                config: &config,
                authorization: &authorization,
            },
            fresh_id,
        ) {
            Ok(staged) => staged,
            Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                audit_reservation.finish()?;
                return proposal_quota_exceeded_response(
                    crate::proposal_store::quota_failure(&error).expect("typed quota failure"),
                );
            }
            Err(error) if crate::threads_gate::scheduled_publication_failure(&error).is_some() => {
                audit_reservation.finish()?;
                return api_error(
                    409,
                    "scheduled_publication_invalid",
                    "Output-format did not meet its bounded scheduled-publication contract.",
                    Some(
                        crate::threads_gate::scheduled_publication_failure(&error)
                            .expect("typed publication failure")
                            .details(),
                    ),
                );
            }
            Err(error) => return Err(error),
        };
        checkpoint(Phase::FinalizeBegin);
        audit_reservation.finish()?;
        checkpoint(Phase::FinalizeReady);
        return json_response(
            202,
            &json!({
                "ok": true, "disposition": "staged", "proposalId": staged.proposal_id,
                "pendingPath": staged.pending_path.display().to_string(),
                "scheduledProposal": staged.scheduled,
                "threadsGate": gate_report.to_json(),
            }),
        );
    }

    #[cfg(test)]
    tests::output_auto_cases::run_ordinary_admission_hook();
    let apply_now = crate::threads_clock::now(coven_home)?;
    let admitted_config = serde_json::to_vec(&config)?;
    let mut final_routing_check = || {
        anyhow::ensure!(
            fresh_id.is_none(),
            "fresh intake requires a scheduled veto window"
        );
        pause_threads_final_commit_fixture(coven_home)?;
        let current_config = ward::WardConfig::load(&workspace)?
            .context("ordinary apply Ward configuration is unavailable")?;
        anyhow::ensure!(
            serde_json::to_vec(&current_config)? == admitted_config,
            "ordinary apply Ward authority changed after intake"
        );
        let current_identity = crate::ward_identity::candidate_identity_context(
            coven_home,
            familiar_id,
            &workspace,
            &current_config,
            &edits,
            &authorization,
            Some(&adjudication.decisions),
        );
        anyhow::ensure!(
            crate::ward_identity::candidate_rejection(&current_config, current_identity.as_ref())?
                .is_none(),
            "ordinary apply identity predicates no longer hold"
        );
        anyhow::ensure!(
            crate::ward_identity::candidate_binding(&current_config, current_identity.as_ref())?
                == gate_report.identity_evidence,
            "ordinary apply identity evidence changed after intake"
        );
        anyhow::ensure!(
            !crate::output_format_auto::intercepts(&workspace, &config, &adjudication.decisions)?,
            "ordinary apply admission changed to configured output-format routing"
        );
        Ok(())
    };
    let (report, apply_cleanup_error) = match ward.apply_admitted(
        &edits,
        &authorization,
        &admission,
        Some(&mut final_routing_check),
    ) {
        Ok(report) => (report, None),
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            match ward::direct_apply_failure(&error).cloned() {
                Some(ward::DirectApplyFailure::RolledBack) => {
                    audit_reservation.finish()?;
                    return api_error(
                        500,
                        "ward_apply_failed",
                        &format!(
                            "The Ward could not apply the batch; all writes were rolled back: \
                             {error:#}"
                        ),
                        Some(json!({ "writeApplied": false })),
                    );
                }
                Some(ward::DirectApplyFailure::RolledBackCleanupFailed { targets }) => {
                    audit_reservation.finish()?;
                    return api_error(
                        500,
                        "ward_apply_rollback_cleanup_failed",
                        &format!(
                            "The Ward rolled back the file writes but could not remove every \
                             temporary staging or backup artifact: {error:#}"
                        ),
                        Some(json!({
                            "writeApplied": false,
                            "targets": targets,
                            "retrySafe": false,
                        })),
                    );
                }
                Some(ward::DirectApplyFailure::Applied(report)) => {
                    audit_reservation.preserve_if_unfinished();
                    (report, Some(format!("{error:#}")))
                }
                Some(ward::DirectApplyFailure::Ambiguous { targets }) => {
                    audit_reservation.preserve()?;
                    return api_error(
                        500,
                        "ward_apply_ambiguous",
                        &format!(
                            "The Ward could not prove that the failed batch was fully rolled back: \
                             {error:#}"
                        ),
                        Some(json!({
                            "writeApplied": Value::Null,
                            "targets": targets,
                            "retrySafe": false,
                        })),
                    );
                }
                None => return Err(error),
            }
        }
    };
    let changes: Vec<Value> = report.changes.iter().map(ward_change_json).collect();
    let threads_gate_json = gate_report.to_json();
    if report.is_refused() {
        audit_reservation.finish()?;
        return api_error(
            403,
            "ward_refused",
            "The Ward refused the proposal; nothing was written.",
            Some(json!({ "changes": changes, "threadsGate": threads_gate_json })),
        );
    }
    if report.is_held() {
        // Gate 3 (docs/design/ward-gate3-coherence.md G3.1): a proposal held
        // *solely* for Tier-1 coherence review is staged for the principal
        // instead of dead-ending. Tier-0 targets have already been rejected,
        // and future hold verdicts fail closed rather than being staged.
        let coherence_only = report.changes.iter().all(|change| {
            matches!(
                change.decision.verdict,
                ward::Verdict::Allow
                    | ward::Verdict::AllowWithLog
                    | ward::Verdict::RequiresCoherenceReview
            )
        });
        if coherence_only {
            let staged_edits: Vec<ward::FileEdit> = report
                .changes
                .iter()
                .zip(edits.iter())
                .map(|(change, edit)| {
                    ward::FileEdit::new(change.decision.resolved.clone(), edit.new_contents.clone())
                })
                .collect();
            let staged = crate::threads_gate::stage_coherence_proposal(
                &mut audit_reservation,
                coven_home,
                &staged_edits,
                crate::threads_gate::StagingProbeContext {
                    familiar_id,
                    workspace: &workspace,
                    config: &config,
                    authorization: &authorization,
                },
                fresh_id,
            );
            let staged = match staged {
                Ok(staged) => staged,
                Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                    let limit = crate::proposal_store::quota_failure(&error)
                        .expect("guard established a typed pending proposal quota failure");
                    audit_reservation.finish()?;
                    return proposal_quota_exceeded_response(limit);
                }
                Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
                    let limit = ward::ward_edit_budget_failure(&error)
                        .expect("guard established a typed Ward budget failure");
                    audit_reservation.release_if_unneeded()?;
                    return ward_apply_too_large_response(limit);
                }
                Err(error)
                    if crate::threads_gate::scheduled_publication_failure(&error).is_some() =>
                {
                    let failure = crate::threads_gate::scheduled_publication_failure(&error)
                        .expect("guard established a typed scheduled publication failure");
                    audit_reservation.finish()?;
                    return api_error(
                        409,
                        "scheduled_publication_invalid",
                        "Ward approval metadata could not produce authoritative scheduled-publication evidence for this request.",
                        Some(failure.details()),
                    );
                }
                Err(error) => return Err(error),
            };
            audit_reservation.finish()?;
            let mut body = json!({
                "ok": true,
                "disposition": "staged",
                "proposalId": staged.proposal_id,
                "pendingPath": staged.pending_path.display().to_string(),
                "changes": changes,
                "threadsGate": threads_gate_json,
            });
            let object = body
                .as_object_mut()
                .expect("staged proposal response is an object");
            if let Some(scheduled) = staged.scheduled.as_ref() {
                object.insert("scheduledProposal".to_string(), json!(scheduled));
            } else {
                object.insert("reviewKind".to_string(), json!("coherence"));
            }
            return json_response(202, &body);
        }
        audit_reservation.finish()?;
        return json_response(
            202,
            &json!({
                "ok": true,
                "disposition": "held",
                "changes": changes,
                "threadsGate": threads_gate_json,
            }),
        );
    }
    audit_reservation.preserve_if_unfinished();
    maybe_pause_direct_apply_before_audit(coven_home, familiar_id);
    // Gate 4 persistence (#414): the audit records returned to the client
    // also land in the append-only ward_audit ledger, so applied writes stay
    // observable across daemon restarts. The audit rows and any protected
    // baseline advances commit as one durable transaction before the 200
    // (#1640), so neither DB effect can survive without the other.
    // On persistence failure, return a structured 500 that includes the applied
    // changes so clients can distinguish "write applied, audit failed" from a
    // full failure and avoid blind retries that would produce duplicate writes.
    if let Err(error) = maybe_fail_direct_audit_store_verification(&store_path)
        .and_then(|()| audit_reservation.verify_store_path(&store_path))
    {
        audit_reservation.preserve()?;
        return direct_audit_persist_failed_response(&changes, &error);
    }
    if let Err(failure) = persist_direct_apply_evidence(
        audit_reservation.connection(),
        familiar_id,
        &workspace,
        &config,
        &report,
        apply_now,
    ) {
        audit_reservation.preserve()?;
        return match failure {
            DirectEvidenceFailure::Audit(error) | DirectEvidenceFailure::Durability(error) => {
                direct_audit_persist_failed_response(&changes, &error)
            }
            DirectEvidenceFailure::Baseline(error) => json_response(
                500,
                &json!({
                    "error": {
                        "code": "ward_baseline_advance_failed",
                        "message": format!(
                            "The file write was applied, but protected-surface baseline \
                             advancement failed, so neither its audit evidence nor the \
                             baseline advance was recorded: {error:#}"
                        ),
                        "details": {
                            "writeApplied": true,
                            "retrySafe": false,
                        },
                    },
                    "changes": changes,
                }),
            ),
        };
    }
    if let Err(error) = audit_reservation.finish() {
        return json_response(
            500,
            &json!({
                "error": {
                    "code": "audit_reservation_release_failed",
                    "message": format!(
                        "The file write was applied and audited, but its durable audit \
                         reservation could not be released: {error:#}"
                    ),
                    "details": {
                        "writeApplied": true,
                        "retrySafe": false,
                    },
                },
                "changes": changes,
            }),
        );
    }
    if let Some(error) = apply_cleanup_error {
        return json_response(
            500,
            &json!({
                "error": {
                    "code": "ward_apply_cleanup_failed",
                    "message": format!(
                        "The file write was applied and audited, but temporary backup cleanup \
                         failed: {error}"
                    ),
                    "details": {
                        "writeApplied": true,
                        "retrySafe": false,
                    },
                },
                "changes": changes,
            }),
        );
    }
    json_response(
        200,
        &json!({
            "ok": true,
            "disposition": "applied",
            "changes": changes,
            "threadsGate": threads_gate_json,
        }),
    )
}

/// Which part of a direct write's DB evidence failed. The audit rows and the
/// baseline advances share one durable transaction, so an `Audit` or
/// `Baseline` failure rolls back both. A `Durability` failure covers the
/// mode switch, COMMIT, SQLite sync and the post-COMMIT directory barrier;
/// after a failed barrier the evidence may already be committed.
#[derive(Debug)]
enum DirectEvidenceFailure {
    Audit(anyhow::Error),
    Baseline(anyhow::Error),
    Durability(anyhow::Error),
}

#[derive(Clone, Copy)]
enum DirectEvidenceStage {
    Audit,
    Baseline,
}

/// Persist a direct write's Gate-4 audit rows and applicable protected
/// baseline advances in one durable transaction (#1640). The direct API
/// refuses Tier-0 edits, so the baseline branch is reached only by callers
/// that already hold an applied protected change; this boundary adds no
/// protected-write route.
fn persist_direct_apply_evidence(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    workspace: &Path,
    config: &ward::WardConfig,
    report: &ward::ApplyReport,
    now: time::OffsetDateTime,
) -> std::result::Result<(), DirectEvidenceFailure> {
    let failed = std::cell::Cell::new(None);
    let result = store::durable_transaction(conn, || {
        crate::threads_gate::persist_apply_audit_records_on_connection(
            conn,
            familiar_id,
            workspace,
            config,
            report,
            now,
        )
        .inspect_err(|_| failed.set(Some(DirectEvidenceStage::Audit)))?;
        advance_applied_protected_baselines_on_connection(
            conn,
            familiar_id,
            workspace,
            &report.changes,
        )
        .inspect_err(|_| failed.set(Some(DirectEvidenceStage::Baseline)))
    });
    result.map_err(|error| match failed.get() {
        Some(DirectEvidenceStage::Audit) => DirectEvidenceFailure::Audit(error),
        Some(DirectEvidenceStage::Baseline) => DirectEvidenceFailure::Baseline(error),
        None => DirectEvidenceFailure::Durability(error),
    })
}

fn advance_applied_protected_baselines_on_connection(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    workspace: &Path,
    changes: &[ward::AppliedChange],
) -> Result<()> {
    let protected: Vec<String> = changes
        .iter()
        .filter(|change| {
            change.disposition == ward::Disposition::Applied
                && change.decision.tier == ward::Tier::Protected
        })
        .map(|change| change.decision.resolved.clone())
        .collect();
    if protected.is_empty() {
        return Ok(());
    }
    for surface in protected {
        crate::threads_gate::advance_surface_baseline(conn, familiar_id, workspace, &surface)?;
    }
    Ok(())
}

/// `GET /familiars/{id}/ward` — the declared Ward surface for one familiar.
///
/// Read-only observability twin of [`apply_familiar_edits`]: it loads the same
/// `ward.toml` the write path enforces and reports the tiers as adjudicated —
/// no separate source of truth. Fail-closed shapes mirror the write path: an
/// unknown familiar and a missing `ward.toml` are structured 404s, an invalid
/// config is a 500 (`ward_config_invalid`), never a silent default.
fn familiar_ward_response(coven_home: &Path, familiar_id: &str) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    let known = crate::cockpit_sources::read_familiars(coven_home)?
        .into_iter()
        .any(|familiar| familiar.id == familiar_id);
    if !known {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, familiar_id);
    let config = match ward::WardConfig::load(&workspace) {
        Ok(Some(config)) => config,
        Ok(None) => {
            return api_error(
                404,
                "ward_not_configured",
                "This familiar has no ward.toml; the Ward-enforced write path is unavailable.",
                Some(json!({
                    "id": familiar_id,
                    "workspace": workspace.to_string_lossy(),
                })),
            );
        }
        Err(error) => {
            return api_error(500, "ward_config_invalid", &format!("{error:#}"), None);
        }
    };
    json_response(
        200,
        &json!({
            "ok": true,
            "familiarId": familiar_id,
            "workspace": workspace.to_string_lossy(),
            "ward": {
                "principalKeyFingerprint": config.principal_key_fingerprint,
                "defaultTier": config.default_tier,
                "surface": config.surface,
                "protectedSurface": config.protected_surface,
                "editable": config.editable,
                "approvalTiers": config.approval_tiers,
                "probes": config.probe,
            },
        }),
    )
}

const DEGRADED_WARD_CONFIG_UNPARSEABLE: &str = "ward-config-unparseable";

fn normalize_ward_audit_tier(tier: Option<String>) -> Option<String> {
    tier.map(|value| {
        value
            .parse::<u8>()
            .map(|number| format!("tier_{number}"))
            .unwrap_or(value)
    })
}

/// `GET /familiars/{id}/audit` — the append-only `ward_audit` ledger for one
/// familiar, newest first (#414; RFC-0001 §5.6).
///
/// Read-side twin of the `/edits` write path's Gate 4 persistence: rows come
/// straight from the store the write path appends to — no separate source of
/// truth. Unlike `/ward` this endpoint does not require a live `ward.toml`:
/// the ledger is append-only history and stays observable even after a
/// familiar's Ward config is removed. Unknown familiars are structured 404s.
///
/// Query parameters: `limit` (rows, default 100, max 1000) and `event`
/// (exact `event_type` filter, e.g. `apply_audit`).
fn familiar_audit_response(
    coven_home: &Path,
    familiar_id: &str,
    query: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    if familiar_id.is_empty() || familiar_id.contains('/') {
        return api_error(
            400,
            "invalid_request",
            "Familiar id is required and must not contain '/'.",
            None,
        );
    }
    if crate::familiar_identity::resolve(coven_home, familiar_id)?.is_none() {
        return api_error(
            404,
            "familiar_not_found",
            "No familiar with that id is declared in familiars.toml.",
            Some(json!({ "id": familiar_id })),
        );
    }
    let limit = match query.and_then(|q| query_param(q, "limit")) {
        None => 100_i64,
        Some(raw) => match raw.parse::<i64>() {
            Ok(n) if (1..=1000).contains(&n) => n,
            _ => {
                return api_error(
                    400,
                    "invalid_request",
                    "Query parameter `limit` must be an integer between 1 and 1000.",
                    Some(json!({ "limit": raw })),
                );
            }
        },
    };
    let event = match query.and_then(|q| query_param(q, "event")) {
        Some(event) => {
            if let Err(message) = validate_ward_audit_event_tag(event) {
                let message = message.to_string();
                return api_error(
                    400,
                    "invalid_request",
                    &message,
                    Some(json!({ "event": event })),
                );
            }
            Some(event)
        }
        None => None,
    };

    let records: Vec<Value> = with_read_store(pool, coven_home, |conn| {
        let mut sql = String::from(
            "SELECT id, event_type, proposal_id, ward_version, ward_hash,
                    CAST(tier AS TEXT),
                    decision, approver, diff_hash, detail, files_touched, channel,
                    thread_id, submitted_at, decided_at, recorded_at
             FROM ward_audit WHERE familiar_id = ?1",
        );
        if event.is_some() {
            sql.push_str(" AND event_type = ?3");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?2");
        let mut statement = conn.prepare_cached(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
            let ward_hash: Vec<u8> = row.get(4)?;
            let tier = normalize_ward_audit_tier(row.get(5)?);
            let diff_hash: Option<Vec<u8>> = row.get(8)?;
            let detail: Option<String> = row.get(9)?;
            let files_touched: String = row.get(10)?;
            let files_touched = serde_json::from_str::<Value>(&files_touched)
                .ok()
                .filter(Value::is_array)
                .unwrap_or_else(|| json!([]));
            let (detail, detail_raw) = match detail {
                Some(raw) => match serde_json::from_str::<Value>(&raw) {
                    Ok(parsed) => (parsed, None),
                    Err(_) => (Value::Null, Some(raw)),
                },
                None => (Value::Null, None),
            };
            let mut record = serde_json::Map::from_iter([
                ("id".to_string(), json!(row.get::<_, i64>(0)?)),
                ("eventType".to_string(), json!(row.get::<_, String>(1)?)),
                (
                    "proposalId".to_string(),
                    json!(row.get::<_, Option<String>>(2)?),
                ),
                (
                    "wardVersion".to_string(),
                    json!(row.get::<_, Option<String>>(3)?),
                ),
                ("wardHash".to_string(), json!(hex_string(&ward_hash))),
                ("tier".to_string(), json!(tier)),
                ("decision".to_string(), json!(row.get::<_, String>(6)?)),
                (
                    "approver".to_string(),
                    json!(row.get::<_, Option<String>>(7)?),
                ),
                (
                    "diffSha256".to_string(),
                    json!(diff_hash.as_deref().map(hex_string)),
                ),
                ("detail".to_string(), detail),
                ("filesTouched".to_string(), files_touched),
                (
                    "channel".to_string(),
                    json!(row.get::<_, Option<String>>(11)?),
                ),
                (
                    "threadId".to_string(),
                    json!(row.get::<_, Option<String>>(12)?),
                ),
                ("submittedAt".to_string(), json!(row.get::<_, String>(13)?)),
                ("decidedAt".to_string(), json!(row.get::<_, String>(14)?)),
                ("recordedAt".to_string(), json!(row.get::<_, String>(15)?)),
            ]);
            if let Some(raw) = detail_raw {
                record.insert("detailRaw".to_string(), Value::String(raw));
            }
            Ok(Value::Object(record))
        };
        let rows = match event {
            Some(event) => statement
                .query_map(rusqlite::params![familiar_id, limit, event], map_row)?
                .collect::<rusqlite::Result<_>>()?,
            None => statement
                .query_map(rusqlite::params![familiar_id, limit], map_row)?
                .collect::<rusqlite::Result<_>>()?,
        };
        Ok(rows)
    })?;
    json_response(
        200,
        &json!({
            "ok": true,
            "familiarId": familiar_id,
            "records": records,
        }),
    )
}

// `proposal_outcome_unresolved` is accepted too, in
// `validate_ward_audit_event_tag`: its name comes from coven-threads-core,
// whose `tag()` is not a const fn, so it cannot be listed here.
pub(crate) const WARD_AUDIT_EVENT_TAGS: &[&str] = &[
    "proposal_submitted",
    "proposal_window_opened",
    "proposal_approved",
    "proposal_rejected",
    "proposal_vetoed",
    "ward_updated",
    "memory_entry_admitted",
    "principal_authorized_write",
    "validation_verdict",
    "compaction_ledger",
    "apply_audit",
];

pub(crate) fn validate_ward_audit_event_tag(event: &str) -> Result<()> {
    anyhow::ensure!(
        !event.is_empty()
            && event
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "Query parameter `event` must be a lowercase ASCII event tag containing only lowercase letters, digits, and `_`."
    );
    anyhow::ensure!(
        WARD_AUDIT_EVENT_TAGS.contains(&event)
            || event == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag(),
        "Query parameter `event` must be a known ward_audit event tag."
    );
    Ok(())
}

#[cfg(test)]
mod audit_capacity_tests {
    use super::*;

    fn seed_warded_familiar(home: &Path) -> Result<PathBuf> {
        super::tests::seed_warded_familiar(home)
    }

    fn post_edits(home: &Path, body: &str) -> Result<ApiResponse> {
        super::tests::post_edits(home, body)
    }

    fn saturate_ward_audit_capacity(home: &Path) -> Result<i64> {
        super::tests::saturate_ward_audit_capacity(home)
    }

    fn direct_ward_audit_reservation_bytes(
        home: &Path,
        body_bytes: usize,
        edit_count: usize,
    ) -> Result<i64> {
        super::tests::direct_ward_audit_reservation_bytes(home, body_bytes, edit_count)
    }

    fn grow_test_wal_past(
        conn: &rusqlite::Connection,
        store_path: &Path,
        minimum_bytes: u64,
    ) -> Result<u64> {
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE IF NOT EXISTS ward_audit_wal_fill (
                 id INTEGER PRIMARY KEY,
                 payload BLOB NOT NULL
             );",
        )?;
        let wal_path = PathBuf::from(format!("{}-wal", store_path.display()));
        for _ in 0..64 {
            conn.execute(
                "INSERT INTO ward_audit_wal_fill(payload) VALUES(zeroblob(65536))",
                [],
            )?;
            let wal_bytes = std::fs::metadata(&wal_path)
                .map(|metadata| metadata.len())
                .unwrap_or_default();
            if wal_bytes > minimum_bytes {
                return Ok(wal_bytes);
            }
        }
        anyhow::bail!("test WAL did not grow beyond {minimum_bytes} bytes")
    }

    #[test]
    fn ward_audit_capacity_rejects_stage_before_proposal_publication() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        let target = workspace.join("reviewed/skill.md");
        std::fs::create_dir_all(target.parent().context("reviewed parent")?)?;
        std::fs::write(&target, "before")?;
        let before = std::fs::read(&target)?;
        saturate_ward_audit_capacity(home)?;

        let response = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"must not stage"}]}"#,
        )
        .expect("capacity exhaustion must be a stable API response");

        assert_eq!(response.status, 507, "got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(body["error"]["details"]["resource"], "ledger");
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert_eq!(std::fs::read(&target)?, before);
        assert!(
            std::fs::read_dir(home.join("pending"))
                .map(
                    |entries| entries.filter_map(std::result::Result::ok).all(|entry| {
                        !crate::proposal_store::is_active_proposal_file(
                            &entry.file_name().to_string_lossy(),
                        )
                    })
                )
                .unwrap_or(true),
            "capacity refusal must not publish a proposal"
        );
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_rejects_direct_tier2_before_write() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("notes"))?;
        let target = workspace.join("notes/today.md");
        std::fs::write(&target, "before")?;
        saturate_ward_audit_capacity(home)?;

        let response = post_edits(
            home,
            r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#,
        )
        .expect("capacity exhaustion must be a stable API response");

        assert_eq!(response.status, 507, "got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(body["error"]["details"]["resource"], "ledger");
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert_eq!(std::fs::read_to_string(target)?, "before");
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_rejects_decisions_before_claim_or_target_write() -> Result<()> {
        for decision in ["approve", "reject"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let workspace = seed_warded_familiar(home)?;
            std::fs::create_dir_all(workspace.join("reviewed"))?;
            std::fs::write(workspace.join("reviewed/skill.md"), "before")?;
            let staged = post_edits(
                home,
                r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
            )?;
            let staged_body: Value = serde_json::from_str(&staged.body)?;
            let proposal_id = staged_body["proposalId"].as_str().context("proposal id")?;
            let pending = PathBuf::from(
                staged_body["pendingPath"]
                    .as_str()
                    .context("pending path")?,
            );
            let pending_before = std::fs::read(&pending)?;
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            let audit_before: i64 =
                conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
            drop(conn);
            saturate_ward_audit_capacity(home)?;

            let response = handle_request_with_body(
                "POST",
                &format!("/api/v1/threads/proposals/{proposal_id}/{decision}"),
                home,
                None,
                Some("{}"),
            )
            .expect("capacity exhaustion must be a stable API response");

            assert_eq!(response.status, 507, "{decision}: {}", response.body);
            let body: Value = serde_json::from_str(&response.body)?;
            assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
            assert_eq!(body["error"]["details"]["resource"], "ledger");
            assert_eq!(body["error"]["details"]["writeApplied"], false);
            assert_eq!(std::fs::read(&pending)?, pending_before);
            assert_eq!(
                std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
                "before"
            );
            assert!(
                find_any_pending_decision_claim(home, proposal_id).is_none(),
                "capacity refusal must not leave a decision claim"
            );
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            let audit_after: i64 =
                conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
            assert_eq!(audit_after, audit_before);
            let reservations: i64 = conn.query_row(
                "SELECT COUNT(*) FROM coven_ward_audit_reservations",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(reservations, 0);
        }
        Ok(())
    }

    #[test]
    fn stage_reject_cycles_stop_at_durable_audit_capacity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("reviewed"))?;
        std::fs::write(workspace.join("reviewed/skill.md"), "before")?;

        let staged = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"first"}]}"#,
        )?;
        let staged: Value = serde_json::from_str(&staged.body)?;
        let proposal_id = staged["proposalId"].as_str().context("proposal id")?;
        let rejected = handle_request_with_body(
            "POST",
            &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
            home,
            None,
            Some("{}"),
        )?;
        assert_eq!(rejected.status, 200, "got {}", rejected.body);

        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (used, rows): (i64, i64) = conn.query_row(
            "SELECT capacity.used_bytes, COUNT(audit.id)
             FROM coven_ward_audit_capacity AS capacity
             LEFT JOIN ward_audit AS audit ON TRUE
             WHERE capacity.singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(rows, 2);
        conn.execute(
            "UPDATE coven_ward_audit_capacity
             SET limit_bytes = ?1
             WHERE singleton = 1",
            [used],
        )?;
        drop(conn);

        let blocked = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"second"}]}"#,
        )?;

        assert_eq!(blocked.status, 507, "got {}", blocked.body);
        assert_eq!(
            std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
            "before"
        );
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert_eq!(
            conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row
                .get::<_, i64>(0))?,
            2
        );
        Ok(())
    }

    #[test]
    fn ward_audit_capacity_serializes_concurrent_direct_writes_before_mutation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("notes"))?;
        std::fs::write(workspace.join("notes/a.md"), "before")?;
        std::fs::write(workspace.join("notes/b.md"), "before")?;
        let bodies = [
            r#"{"edits":[{"target":"notes/a.md","contents":"after-a"}]}"#.to_string(),
            r#"{"edits":[{"target":"notes/b.md","contents":"after-b"}]}"#.to_string(),
        ];
        let reservation = bodies
            .iter()
            .map(|body| direct_ward_audit_reservation_bytes(home, body.len(), 1))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .context("reservation fixture")?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        conn.execute(
            "UPDATE coven_ward_audit_capacity
         SET limit_bytes = ?1, used_bytes = 0
         WHERE singleton = 1",
            [reservation],
        )?;
        drop(conn);

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let writers = bodies
            .into_iter()
            .map(|body| {
                let home = home.to_path_buf();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || -> Result<ApiResponse> {
                    barrier.wait();
                    post_edits(&home, &body)
                })
            })
            .collect::<Vec<_>>();
        let responses = writers
            .into_iter()
            .map(|writer| writer.join().expect("Ward writer did not panic"))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            responses
                .iter()
                .filter(|response| response.status == 200)
                .count(),
            1,
            "{responses:?}"
        );
        assert_eq!(
            responses
                .iter()
                .filter(|response| {
                    response.status == 507
                        && serde_json::from_str::<Value>(&response.body).is_ok_and(|body| {
                            body["error"]["code"] == "ward_audit_capacity_exceeded"
                                && body["error"]["details"]["writeApplied"] == false
                        })
                })
                .count(),
            1,
            "{responses:?}"
        );
        let changed = [
            std::fs::read_to_string(workspace.join("notes/a.md"))? == "after-a",
            std::fs::read_to_string(workspace.join("notes/b.md"))? == "after-b",
        ];
        assert_eq!(changed.into_iter().filter(|changed| *changed).count(), 1);
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let audits: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(audits, 1);
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 0);
        Ok(())
    }

    #[test]
    fn ward_audit_wal_checkpoint_reclaims_idle_wal_but_rejects_pinned_wal() -> Result<()> {
        let body = r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#;

        let idle = tempfile::tempdir()?;
        let idle_home = idle.path();
        let idle_workspace = seed_warded_familiar(idle_home)?;
        std::fs::create_dir_all(idle_workspace.join("notes"))?;
        std::fs::write(idle_workspace.join("notes/today.md"), "before")?;
        let idle_store_path = idle_home.join("coven.sqlite3");
        let idle_reservation = u64::try_from(direct_ward_audit_reservation_bytes(
            idle_home,
            body.len(),
            1,
        )?)?;
        let idle_wal_limit = idle_reservation + 64 * 1024;
        let idle_writer = store::open_store(&idle_store_path)?;
        idle_writer.execute(
            "UPDATE coven_ward_audit_capacity
         SET wal_limit_bytes = ?1
         WHERE singleton = 1",
            [i64::try_from(idle_wal_limit)?],
        )?;
        let idle_wal_before = grow_test_wal_past(&idle_writer, &idle_store_path, idle_wal_limit)?;

        let admitted = post_edits(idle_home, body)?;

        assert_eq!(
            admitted.status, 200,
            "an idle WAL should be checkpointed before admission: {}",
            admitted.body
        );
        assert_eq!(
            std::fs::read_to_string(idle_workspace.join("notes/today.md"))?,
            "after"
        );
        let idle_wal_after = std::fs::metadata(format!("{}-wal", idle_store_path.display()))
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        assert!(
            idle_wal_after < idle_wal_before,
            "checkpoint did not reduce the idle WAL ({idle_wal_before} -> {idle_wal_after})"
        );

        let pinned = tempfile::tempdir()?;
        let pinned_home = pinned.path();
        let pinned_workspace = seed_warded_familiar(pinned_home)?;
        std::fs::create_dir_all(pinned_workspace.join("notes"))?;
        std::fs::write(pinned_workspace.join("notes/today.md"), "before")?;
        let pinned_store_path = pinned_home.join("coven.sqlite3");
        let pinned_reservation = u64::try_from(direct_ward_audit_reservation_bytes(
            pinned_home,
            body.len(),
            1,
        )?)?;
        let pinned_wal_limit = pinned_reservation + 64 * 1024;
        let pinned_reader = rusqlite::Connection::open(&pinned_store_path)?;
        pinned_reader.execute_batch("BEGIN; SELECT COUNT(*) FROM ward_audit;")?;
        let pinned_writer = store::open_initialized_store(&pinned_store_path)?;
        pinned_writer.execute(
            "UPDATE coven_ward_audit_capacity
         SET wal_limit_bytes = ?1
         WHERE singleton = 1",
            [i64::try_from(pinned_wal_limit)?],
        )?;
        grow_test_wal_past(&pinned_writer, &pinned_store_path, pinned_wal_limit)?;

        let blocked = post_edits(pinned_home, body)?;

        assert_eq!(blocked.status, 507, "got {}", blocked.body);
        let blocked: Value = serde_json::from_str(&blocked.body)?;
        assert_eq!(blocked["error"]["code"], "ward_audit_capacity_exceeded");
        assert_eq!(blocked["error"]["details"]["resource"], "wal");
        assert_eq!(blocked["error"]["details"]["writeApplied"], false);
        assert_eq!(
            std::fs::read_to_string(pinned_workspace.join("notes/today.md"))?,
            "before"
        );
        Ok(())
    }
}

/// Lowercase hex of raw hash bytes for API payloads.
fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `GET /api/v1/threads/proposals[/:id]` — the pending-proposal read surface
/// (Gate 3 PR 3, `docs/design/ward-gate3-coherence.md` G3.3).
///
/// Lists what is waiting at `~/.coven/pending/` for the principal: both
/// authority-lane (Tier-0 `DegradeToProposal`) and coherence-lane (Tier-1
/// hold) proposals, distinguished by `reviewKind` (absent in a staged file ⇒
/// `authority`). A missing directory is an empty list; an unreadable or
/// corrupt pending file is reported once as a `degraded` entry and quarantined
/// rather than aborting the fleet read. List calls parse at most 64 entries in
/// stable filename/cursor order; detail calls parse only the addressed file.
fn quarantine_degraded_proposal(
    coven_home: &Path,
    path: &Path,
    file_name: &str,
    reason: &'static str,
) -> Value {
    let quarantined = match crate::proposal_store::quarantine(coven_home, path, "invalid") {
        Ok(Some(destination)) => {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposals: quarantined invalid pending file {} at {}",
                    path.display(),
                    destination.display()
                ),
            );
            true
        }
        Ok(None) => false,
        Err(error) => {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposals: failed to quarantine invalid pending file {}: {error:#}",
                    path.display()
                ),
            );
            false
        }
    };
    json!({
        "degraded": {
            "file": file_name,
            "reason": reason,
            "quarantined": quarantined,
        },
    })
}

fn threads_proposals_response(
    coven_home: &Path,
    id: Option<&str>,
    query: Option<&str>,
) -> Result<ApiResponse> {
    const DEFAULT_LIMIT: usize = crate::proposal_store::MAX_PENDING_PROPOSALS;
    const MAX_LIMIT: usize = crate::proposal_store::MAX_PENDING_PROPOSALS;

    let (requested_limit, requested_cursor) = if id.is_some() {
        (1, None)
    } else {
        let limit = match query.and_then(|query| query_param(query, "limit")) {
            Some(raw) => match raw.parse::<usize>() {
                Ok(limit) if (1..=MAX_LIMIT).contains(&limit) => limit,
                _ => {
                    return api_error(
                        400,
                        "invalid_request",
                        "Query parameter `limit` must be between 1 and 64.",
                        Some(json!({ "limit": raw, "maxLimit": MAX_LIMIT })),
                    )
                }
            },
            None => DEFAULT_LIMIT,
        };
        let cursor = match query.and_then(|query| decoded_query_param(query, "cursor")) {
            Some(encoded) => {
                let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(encoded.as_bytes())
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                match decoded {
                    Some(cursor)
                        if !cursor.is_empty()
                            && cursor.len() <= 255
                            && !cursor.contains(['/', '\\'])
                            && cursor.ends_with(".json") =>
                    {
                        Some(cursor)
                    }
                    _ => {
                        return api_error(
                            400,
                            "invalid_request",
                            "Query parameter `cursor` is not a valid proposal-list cursor.",
                            None,
                        )
                    }
                }
            }
            None => None,
        };
        (limit, cursor)
    };

    let pending_dir = coven_home.join("pending");
    let recovery_store = store_path(coven_home);
    let conn = recovery_store
        .try_exists()?
        .then(|| store::open_store(&recovery_store))
        .transpose()?;
    if let Some(conn) = &conn {
        // Ordinary inspection of a live proposal must not wait behind a
        // decision. Recheck all evidence under the write lock only on loss.
        if !window_recovery::missing_windows(coven_home, conn, id)?.is_empty() {
            let _guard = ward_write_audit_lock()
                .lock()
                .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
            window_recovery::restore_for_review(coven_home, conn, id)?;
        }
    }
    crate::proposal_store::reconcile_invalid_active_names(coven_home)?;
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return match id {
                None => json_response(
                    200,
                    &json!({
                        "proposals": [],
                        "limit": requested_limit,
                        "hasMore": false,
                        "nextCursor": Value::Null,
                    }),
                ),
                Some(id) => api_error(
                    404,
                    "proposal_not_found",
                    "No pending proposal with that id.",
                    Some(json!({ "id": id })),
                ),
            }
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };

    let (paths, limit, has_more, next_cursor): (Vec<PathBuf>, usize, bool, Option<String>) =
        if let Some(id) = id {
            let proposal_id =
                Uuid::parse_str(id).context("validated proposal id stopped parsing")?;
            (
                find_pending_proposal(coven_home, proposal_id)?
                    .into_iter()
                    .collect(),
                1,
                false,
                None,
            )
        } else {
            let mut candidates = BTreeMap::new();
            let candidate_cap = requested_limit.saturating_add(1);
            for entry in entries {
                let entry = entry?;
                let path = entry.path();
                let Some(file_name) = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                else {
                    continue;
                };
                if !crate::proposal_store::is_pending_proposal_file(&file_name) {
                    continue;
                }
                if requested_cursor
                    .as_ref()
                    .is_some_and(|cursor| file_name.as_str() <= cursor.as_str())
                {
                    continue;
                }
                candidates.insert(file_name, path);
                if candidates.len() > candidate_cap {
                    candidates.pop_last();
                }
            }
            let has_more = candidates.len() > requested_limit;
            if has_more {
                candidates.pop_last();
            }
            let next_cursor = has_more
                .then(|| candidates.last_key_value().map(|(name, _)| name))
                .flatten()
                .map(|name| {
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(name.as_bytes())
                });
            (
                candidates.into_values().collect(),
                requested_limit,
                has_more,
                next_cursor,
            )
        };

    let mut proposals = Vec::new();
    for path in paths {
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let Some(raw) = read_pending_proposal_file(&path).ok() else {
            proposals.push(quarantine_degraded_proposal(
                coven_home,
                &path,
                &file_name,
                "proposal-unparseable",
            ));
            continue;
        };
        let Some(document) = ProposalEnvelopeDocument::parse_preflighted(&raw).ok() else {
            proposals.push(quarantine_degraded_proposal(
                coven_home,
                &path,
                &file_name,
                "proposal-unparseable",
            ));
            continue;
        };
        drop(raw);
        let (mut probes, mut probe_evidence_degraded) = match document.probes.as_deref() {
            Some(value) => {
                match serde_json::from_str::<Vec<crate::ward_probes::SurfaceProbeReport>>(
                    value.get(),
                ) {
                    Ok(probes) => (Some(probes), None),
                    Err(_) => (None, Some("proposal-probes-unparseable")),
                }
            }
            None => (None, None),
        };
        let scheduled = document.scheduled();
        let proposal = document.pending();
        let Some(familiar_id) = human_familiar_id_for_weave(coven_home, proposal.familiar_id)?
        else {
            // A proposal whose familiar vanished from familiars.toml cannot
            // be decided; degrade it instead of emitting familiarId: null.
            proposals.push(json!({
                "degraded": { "file": file_name, "reason": "proposal-familiar-missing" },
            }));
            continue;
        };
        if let Some(reports) = probes.as_deref() {
            let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
            let validation = match ward::WardConfig::load(&workspace) {
                Ok(Some(config)) => crate::ward_probes::validate_staged_reports(
                    &workspace, &config, proposal, reports,
                ),
                Ok(None) | Err(_) => crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
            };
            match validation {
                crate::ward_probes::ProbeEvidenceValidation::Valid => {}
                crate::ward_probes::ProbeEvidenceValidation::Stale => {
                    probes = None;
                    probe_evidence_degraded = Some("proposal-probes-stale");
                }
                crate::ward_probes::ProbeEvidenceValidation::Inconsistent => {
                    probes = None;
                    probe_evidence_degraded = Some("proposal-probes-inconsistent");
                }
            }
        }
        let targets: Vec<String> = proposal
            .edits
            .iter()
            .map(|edit| edit.surface.as_str().to_string())
            .collect();
        let probe_summary = probes
            .as_deref()
            .map(crate::ward_probes::ProbeSummary::from_reports)
            .unwrap_or_else(|| crate::ward_probes::ProbeSummary::unscored_targets(targets.len()));
        let format = time::format_description::well_known::Rfc3339;
        let mut view = json!({
            "proposalId": proposal.id.0.to_string(),
            "familiarId": familiar_id,
            "familiarUuid": proposal.familiar_id.0.to_string(),
            "writer": proposal.writer.as_str(),
            "stagedAt": proposal.staged_at.format(&format).ok(),
            "targets": targets,
            "proposalRevision": document.revision()?,
            "probeSummary": probe_summary,
        });
        if let Some(conn) = &conn {
            if window_recovery::visibility_interrupted(conn, &proposal.id.to_string())? {
                view["automaticSettlementBlockedReason"] =
                    json!("proposal-window-visibility-interrupted");
            }
        }
        if let Some(reason) = probe_evidence_degraded {
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert(
                    "probeEvidenceDegraded".to_string(),
                    json!({ "reason": reason }),
                );
        }
        if id.is_some() {
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert("probes".to_string(), json!(probes.unwrap_or_default()));
        }
        if let Some(scheduled) = &scheduled {
            let approval_path = coven_threads_core::ApprovalPathWireEnvelope::from_classification(
                scheduled.classification(),
                Some(proposal.staged_at),
            )
            .map_err(anyhow::Error::msg)
            .context("building approval path wire envelope")?;
            let affected_regions: Vec<&str> = scheduled
                .classification()
                .affected_regions
                .iter()
                .map(coven_threads_core::SurfaceRegionId::as_str)
                .collect();
            let view = view
                .as_object_mut()
                .expect("proposal view is always a JSON object");
            view.insert(
                "approvalPath".to_string(),
                serde_json::to_value(approval_path)?,
            );
            let lifecycle = serde_json::to_value(scheduled.lifecycle())?;
            view.insert(
                "lifecycle".to_string(),
                lifecycle.get("state").cloned().unwrap_or(Value::Null),
            );
            if let Some(reason) = lifecycle.get("reason") {
                view.insert("blockedReason".to_string(), reason.clone());
            }
            view.insert(
                "earliestClose".to_string(),
                json!(scheduled
                    .earliest_close()
                    .and_then(|value| value.format(&format).ok())),
            );
            view.insert("affectedRegions".to_string(), json!(affected_regions));
        } else {
            let review_kind = document.review_kind.as_deref().unwrap_or("authority");
            view.as_object_mut()
                .expect("proposal view is always a JSON object")
                .insert("reviewKind".to_string(), json!(review_kind));
        }
        proposals.push(view);
    }

    match id {
        None => json_response(
            200,
            &json!({
                "proposals": proposals,
                "limit": limit,
                "hasMore": has_more,
                "nextCursor": next_cursor,
            }),
        ),
        Some(id) => match proposals
            .into_iter()
            .find(|proposal| proposal["proposalId"] == id)
        {
            Some(proposal) => json_response(200, &json!({ "proposal": proposal })),
            None => api_error(
                404,
                "proposal_not_found",
                "No pending proposal with that id.",
                Some(json!({ "id": id })),
            ),
        },
    }
}

fn threads_weaves_response(
    coven_home: &Path,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let entries = with_read_store(pool, coven_home, |conn| {
        let mut entries = Vec::new();
        for familiar in crate::cockpit_sources::read_familiars(coven_home)? {
            let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar.id);
            let config = match ward::WardConfig::load(&workspace) {
                Ok(Some(config)) => config,
                Ok(None) => continue,
                Err(error) => {
                    let message = format!(
                        "threads/weaves: skipping familiar {} because ward config failed to load: {error:#}",
                        familiar.id
                    );
                    eprintln!("coven daemon: {message}");
                    crate::daemon::append_daemon_recovery_log(coven_home, &message);
                    entries.push(json!({
                        "degraded": {
                            "familiarId": familiar.id,
                            "reason": DEGRADED_WARD_CONFIG_UNPARSEABLE,
                            "error": sanitize_ward_config_error(&error, &workspace),
                        }
                    }));
                    continue;
                }
            };
            let state = crate::threads_gate::build_weave_state(
                conn,
                &familiar.id,
                &workspace,
                &config,
                &[],
                false,
            )?;
            let coherence = state.weave.coherence();
            let mut weave = serde_json::to_value(state.weave.to_record())
                .context("serializing weave record for Cave threads response")?;
            if let Some(obj) = weave.as_object_mut() {
                obj.insert("familiar_id".to_string(), json!(familiar.id));
            }
            entries.push(json!({ "weave": weave, "coherence": coherence }));
        }
        Ok(entries)
    })?;
    json_response(200, &entries)
}

fn sanitize_ward_config_error(error: &anyhow::Error, workspace: &Path) -> String {
    let ward_path = workspace.join(ward::WARD_CONFIG_FILE);
    let mut sanitized = format!("{error:#}");
    let ward_path_display = ward_path.display().to_string();
    if !ward_path_display.is_empty() {
        sanitized = sanitized.replace(&ward_path_display, ward::WARD_CONFIG_FILE);
    }
    let workspace_display = workspace.display().to_string();
    if !workspace_display.is_empty() {
        sanitized = sanitized.replace(&workspace_display, ".");
    }
    sanitized.split_whitespace().collect::<Vec<_>>().join(" ")
}

struct ProposalDecisionSemantics {
    rejection_event: coven_threads_core::AuditEventType,
    rejection_decision: &'static str,
    approval_path_label: String,
    window_close: Option<coven_threads_core::ProposalWindowCloseAuditDetail>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProposalReplacementIntent {
    proposal_id: Uuid,
    proposal_revision: String,
}

fn proposal_decision_semantics(
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    decision: &str,
    note: Option<&str>,
    now: time::OffsetDateTime,
    expired: bool,
    superseded: bool,
    owner_replacing_restored_window: bool,
) -> std::result::Result<ProposalDecisionSemantics, &'static str> {
    if expired {
        if decision != "reject" {
            return Err("proposal-expiry-decision-invalid");
        }
        let window_close = scheduled
            .filter(|proposal| proposal.veto_deadline().is_some())
            .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
                replay_hash_matched: Some(false),
                rationale: note.map(str::to_string),
            });
        return Ok(ProposalDecisionSemantics {
            rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
            rejection_decision: if window_close.is_some() {
                coven_threads_core::WindowCloseReason::RevalidationFailed.tag()
            } else {
                "expired"
            },
            approval_path_label: scheduled
                .map(|proposal| {
                    proposal
                        .classification()
                        .approval_path
                        .display_label()
                        .to_string()
                })
                .unwrap_or_else(|| "human_review".to_string()),
            window_close,
        });
    }
    let Some(scheduled) = scheduled else {
        return Ok(ProposalDecisionSemantics {
            rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
            rejection_decision: "rejected",
            approval_path_label: "human_review".to_string(),
            window_close: None,
        });
    };
    let path = &scheduled.classification().approval_path;
    let approval_path_label = path.display_label().to_string();
    match (decision, path) {
        ("approve", coven_threads_core::ApprovalPath::HumanApproval) => {}
        ("approve", coven_threads_core::ApprovalPath::HumanApprovalWithRationale) => {
            if note.is_none_or(|note| note.trim().is_empty()) {
                return Err("proposal-rationale-required");
            }
        }
        (
            "approve",
            coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
            | coven_threads_core::ApprovalPath::FamiliarCoherence { .. },
        ) => {
            if scheduled.earliest_close().is_some_and(|close| now < close) {
                return Err("proposal-minimum-visibility-open");
            }
            if scheduled
                .veto_deadline()
                .is_some_and(|deadline| now < deadline)
            {
                return Err("proposal-veto-window-open");
            }
        }
        ("approve", coven_threads_core::ApprovalPath::AutoRegression { veto: None }) => {}
        (
            "reject",
            coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
            | coven_threads_core::ApprovalPath::FamiliarCoherence { .. },
        ) => {
            if !(superseded && owner_replacing_restored_window)
                && scheduled
                    .veto_deadline()
                    .is_some_and(|deadline| now >= deadline)
            {
                return Err("proposal-veto-window-closed");
            }
            return Ok(ProposalDecisionSemantics {
                rejection_event: if superseded {
                    coven_threads_core::AuditEventType::ProposalRejected
                } else {
                    coven_threads_core::AuditEventType::ProposalVetoed
                },
                rejection_decision: if superseded { "superseded" } else { "vetoed" },
                approval_path_label,
                window_close: Some(coven_threads_core::ProposalWindowCloseAuditDetail {
                    reason: if superseded {
                        coven_threads_core::WindowCloseReason::Superseded
                    } else {
                        coven_threads_core::WindowCloseReason::Vetoed
                    },
                    replay_hash_matched: None,
                    rationale: note.map(str::to_string),
                }),
            });
        }
        (
            "reject",
            coven_threads_core::ApprovalPath::HumanApproval
            | coven_threads_core::ApprovalPath::HumanApprovalWithRationale,
        ) => {
            return Ok(ProposalDecisionSemantics {
                rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
                rejection_decision: "rejected",
                approval_path_label,
                window_close: None,
            });
        }
        ("reject", coven_threads_core::ApprovalPath::AutoRegression { veto: None }) => {
            return Err("proposal-not-human-decidable");
        }
        _ => return Err("proposal-decision-invalid"),
    }

    let window_close =
        scheduled
            .veto_deadline()
            .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::Applied,
                replay_hash_matched: Some(true),
                rationale: note.map(str::to_string),
            });
    Ok(ProposalDecisionSemantics {
        rejection_event: coven_threads_core::AuditEventType::ProposalRejected,
        rejection_decision: "rejected",
        approval_path_label,
        window_close,
    })
}

fn scheduled_rejection_window_close(
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    reason: coven_threads_core::WindowCloseReason,
    replay_hash_matched: Option<bool>,
    rationale: Option<&str>,
) -> Option<coven_threads_core::ProposalWindowCloseAuditDetail> {
    scheduled
        .filter(|proposal| proposal.veto_deadline().is_some())
        .map(|_| coven_threads_core::ProposalWindowCloseAuditDetail {
            reason,
            replay_hash_matched,
            rationale: rationale.map(str::to_string),
        })
}

fn revalidate_scheduled_materialized_before(
    workspace: &Path,
    scheduled: &crate::proposal_scheduler::ScheduledProposal,
) -> std::result::Result<(), &'static str> {
    for surface in scheduled.materialized_diff().surfaces() {
        match surface.before.as_deref() {
            Some(expected_before) => {
                let current = crate::threads_gate::read_surface_if_exists(
                    workspace,
                    surface.surface.as_str(),
                )
                .map_err(|_| "proposal-evidence-replay-failed")?;
                if current.as_deref() != Some(expected_before) {
                    return Err("proposal-evidence-diverged");
                }
            }
            None => {
                let current = crate::threads_gate::read_surface_if_exists(
                    workspace,
                    surface.surface.as_str(),
                )
                .map_err(|_| "proposal-evidence-replay-failed")?;
                if current.is_some() {
                    return Err("proposal-evidence-diverged");
                }
            }
        }
    }
    Ok(())
}

fn revalidate_scheduled_approval_policy(
    config: &ward::WardConfig,
    scheduled: &crate::proposal_scheduler::ScheduledProposal,
) -> std::result::Result<(), &'static str> {
    let classification = scheduled.classification();
    let bindings = config
        .compiled_approval_tiers()
        .map_err(|_| "proposal-live-approval-policy-invalid")?;
    if classification.affected_regions.is_empty() {
        return if bindings.is_none() {
            Ok(())
        } else {
            Err("proposal-live-approval-policy-changed")
        };
    }
    let bindings = bindings.ok_or("proposal-live-approval-policy-missing")?;
    let mut live_path: Option<coven_threads_core::ApprovalPath> = None;
    for region in &classification.affected_regions {
        let path = bindings
            .approval_path_for(region)
            .cloned()
            .ok_or("proposal-live-region-unbound")?;
        live_path = Some(match live_path {
            Some(existing) => existing.highest(path),
            None => path,
        });
    }
    if live_path.as_ref() != Some(&classification.approval_path) {
        return Err("proposal-live-approval-policy-changed");
    }
    Ok(())
}

#[cfg(test)]
fn proposal_revision(authority_value: &Value) -> Result<String> {
    let bytes =
        serde_json::to_vec(authority_value).context("serializing proposal revision authority")?;
    parse_proposal_envelope(&bytes)?.revision()
}

fn ward_tier_number(tier: ward::Tier) -> u8 {
    match tier {
        ward::Tier::Protected => 0,
        ward::Tier::Reviewed => 1,
        ward::Tier::Logged => 2,
        ward::Tier::Free => 3,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingReviewKind {
    Authority,
    Coherence,
}

impl PendingReviewKind {
    fn from_stored_value(value: Option<&str>) -> Option<Self> {
        match value {
            None | Some("authority") => Some(Self::Authority),
            Some("coherence") => Some(Self::Coherence),
            Some(_) => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Authority => "authority",
            Self::Coherence => "coherence",
        }
    }
}

struct CoherenceDecisionEvidence {
    validation: crate::ward_probes::ProbeEvidenceValidation,
    summary: crate::ward_probes::ProbeSummary,
    reports: Option<Vec<crate::ward_probes::SurfaceProbeReport>>,
    degraded_reason: Option<&'static str>,
}

fn coherence_decision_evidence(
    probes_value: Option<&serde_json::value::RawValue>,
    workspace: &Path,
    config: &ward::WardConfig,
    pending: &coven_threads_core::PendingProposal,
) -> CoherenceDecisionEvidence {
    let targets = pending.edits.len();
    let reports = probes_value
        .map(|raw| serde_json::from_str::<Vec<crate::ward_probes::SurfaceProbeReport>>(raw.get()))
        .transpose();
    let Ok(Some(reports)) = reports else {
        return CoherenceDecisionEvidence {
            validation: crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
            summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
            reports: None,
            degraded_reason: Some(if probes_value.is_some() {
                "proposal-probes-unparseable"
            } else {
                "proposal-probes-missing"
            }),
        };
    };
    let revalidated =
        crate::ward_probes::revalidate_staged_reports(workspace, config, pending, &reports);
    match (revalidated.validation, revalidated.current) {
        (crate::ward_probes::ProbeEvidenceValidation::Valid, Some(current)) => {
            let summary = crate::ward_probes::ProbeSummary::from_reports(&current);
            CoherenceDecisionEvidence {
                validation: revalidated.validation,
                summary,
                reports: Some(current),
                degraded_reason: None,
            }
        }
        (crate::ward_probes::ProbeEvidenceValidation::Valid, None)
        | (crate::ward_probes::ProbeEvidenceValidation::Inconsistent, _) => {
            CoherenceDecisionEvidence {
                validation: crate::ward_probes::ProbeEvidenceValidation::Inconsistent,
                summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
                reports: None,
                degraded_reason: Some("proposal-probes-inconsistent"),
            }
        }
        (crate::ward_probes::ProbeEvidenceValidation::Stale, _) => CoherenceDecisionEvidence {
            validation: revalidated.validation,
            summary: crate::ward_probes::ProbeSummary::unscored_targets(targets),
            reports: None,
            degraded_reason: Some("proposal-probes-stale"),
        },
    }
}

#[cfg(test)]
fn parse_proposal_envelope(raw: &[u8]) -> Result<ProposalEnvelopeDocument> {
    validate_proposal_envelope_preflight(raw)?;
    ProposalEnvelopeDocument::parse_preflighted(raw)
}

fn read_bounded_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let file = fs::File::open(path)
        .with_context(|| format!("opening proposal envelope {}", path.display()))?;
    let observed_bytes = file
        .metadata()
        .with_context(|| format!("reading proposal metadata {}", path.display()))?
        .len();
    if observed_bytes > PROPOSAL_ENVELOPE_MAX_BYTES {
        return Err(ward::WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes: observed_bytes,
            max_bytes: PROPOSAL_ENVELOPE_MAX_BYTES,
        }
        .into());
    }
    let mut raw = Vec::with_capacity(usize::try_from(observed_bytes).unwrap_or(0));
    file.take(PROPOSAL_ENVELOPE_MAX_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .with_context(|| format!("reading proposal envelope {}", path.display()))?;
    let attempted_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if attempted_bytes > PROPOSAL_ENVELOPE_MAX_BYTES {
        return Err(ward::WardEditBudgetFailure::ProposalEnvelopeBytes {
            attempted_bytes,
            max_bytes: PROPOSAL_ENVELOPE_MAX_BYTES,
        }
        .into());
    }
    Ok(raw)
}

fn read_and_preflight_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let raw = read_bounded_proposal_file(path)?;
    validate_proposal_envelope_preflight(&raw)?;
    Ok(raw)
}

#[cfg(test)]
fn staged_contents_value_len(contents: &Value) -> Result<u64> {
    let encoding = contents
        .get("encoding")
        .and_then(Value::as_str)
        .context("staged contents are missing string encoding")?;
    let data = contents
        .get("data")
        .and_then(Value::as_str)
        .context("staged contents are missing string data")?;
    ward::staged_contents_decoded_len(encoding, data)
}

#[cfg(test)]
fn validate_pending_value_edit_budget(raw_value: &Value) -> Result<ward::WardEditBudget> {
    let pending = raw_value.get("pending").unwrap_or(raw_value);
    let edits = pending
        .get("edits")
        .and_then(Value::as_array)
        .context("pending proposal edits are not an array")?;
    let mut budget = ward::WardEditBudget::for_edit_count(edits.len())?;
    let mut pending_after = BTreeMap::new();
    for edit in edits {
        let contents = edit
            .get("contents")
            .context("pending proposal edit is missing contents")?;
        budget.reserve_retained_content(staged_contents_value_len(contents)?)?;
        let surface = edit
            .get("surface")
            .and_then(Value::as_str)
            .context("pending proposal edit is missing string surface")?;
        let staged: coven_threads_core::StagedContents =
            serde_json::from_value(contents.clone()).context("decoding pending staged contents")?;
        let after = staged.to_bytes().map_err(anyhow::Error::msg)?;
        if pending_after.insert(surface.to_string(), after).is_some() {
            anyhow::bail!("pending proposal contains duplicate surface {surface}");
        }
    }

    let mut materialized_budget = budget;
    if let Some(surfaces) = raw_value
        .pointer("/materialized_diff/surfaces")
        .and_then(Value::as_array)
    {
        ward::WardEditBudget::for_edit_count(surfaces.len())?;
        let mut after_budget = ward::WardEditBudget::for_edit_count(surfaces.len())?;
        let mut materialized_after = BTreeMap::new();
        for surface in surfaces {
            let name = surface
                .get("surface")
                .and_then(Value::as_str)
                .context("materialized surface is missing string surface")?;
            if let Some(before) = surface.get("before").filter(|value| !value.is_null()) {
                let before: Vec<u8> = serde_json::from_value(before.clone())
                    .context("materialized before-image is not a byte array")?;
                materialized_budget
                    .reserve_retained_content(u64::try_from(before.len()).unwrap_or(u64::MAX))?;
            }
            let after = surface
                .get("after")
                .filter(|value| !value.is_null())
                .context("materialized surface is missing after contents")?;
            let after: Vec<u8> = serde_json::from_value(after.clone())
                .context("materialized after-image is not a byte array")?;
            after_budget
                .reserve_retained_content(u64::try_from(after.len()).unwrap_or(u64::MAX))?;
            if materialized_after.insert(name.to_string(), after).is_some() {
                anyhow::bail!("materialized diff contains duplicate surface {name}");
            }
        }
        if pending_after != materialized_after {
            anyhow::bail!("pending edits do not match the materialized diff");
        }
    }

    let mut recovery_budget = budget;
    let before_images = raw_value
        .pointer("/decisionState/beforeImages")
        .and_then(Value::as_array);
    if let Some(before_images) = before_images {
        ward::WardEditBudget::for_edit_count(before_images.len())?;
        for before in before_images {
            if let Some(contents) = before.get("contents").filter(|value| !value.is_null()) {
                recovery_budget.reserve_retained_content(staged_contents_value_len(contents)?)?;
            }
        }
    }

    if let Some(evidence) = raw_value.get("region_evidence").and_then(Value::as_array) {
        let mut replay_budget = ward::WardEditBudget::for_edit_count(evidence.len())?;
        for item in evidence {
            if let Some(replay) = item.get("replay_bytes").filter(|value| !value.is_null()) {
                let replay: Vec<u8> = serde_json::from_value(replay.clone())
                    .context("region replay evidence is not a byte array")?;
                replay_budget
                    .reserve_retained_content(u64::try_from(replay.len()).unwrap_or(u64::MAX))?;
            }
        }
    }

    Ok(if before_images.is_some() {
        recovery_budget
    } else if raw_value.get("materialized_diff").is_some() {
        materialized_budget
    } else {
        budget
    })
}

pub(crate) fn decide_threads_proposal(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    decide_threads_proposal_inner(
        coven_home,
        proposal_id,
        decision,
        body,
        true,
        false,
        Some(OWNER_LOCAL_DECISION_ACTOR),
    )
}

fn decide_threads_proposal_automatic(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    checkpoint(Phase::SchedulerDecisionBegin);
    let response =
        decide_threads_proposal_inner(coven_home, proposal_id, decision, body, false, false, None);
    checkpoint(Phase::SchedulerDecisionReturned);
    response
}

fn expire_threads_proposal(coven_home: &Path, proposal_id: &str) -> Result<ApiResponse> {
    decide_threads_proposal_inner(coven_home, proposal_id, "reject", None, false, true, None)
}

fn scheduler_response_completed(response: &ApiResponse, path: &Path) -> bool {
    if response.status == 200 {
        return true;
    }
    !path.exists()
        && serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|body| body.get("terminal").and_then(Value::as_bool))
            == Some(true)
}

fn proposal_retention_expired(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    now: time::OffsetDateTime,
) -> Result<bool> {
    if bound_proposal_expiry_transition(coven_home, conn, document)?.is_some() {
        return Ok(true);
    }
    if document.scheduled().is_none() {
        match validate_legacy_submission_document(conn, document) {
            Ok(()) => {}
            Err(error)
                if invalid_scheduled_submission_authority(&error)
                    || error.is::<HistoricalDecisionReviewRequired>() =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
    }
    match rejection_only_submission_proof(coven_home, conn, document) {
        Ok(Some(_)) => return Ok(false),
        Ok(None) => {}
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            // Let the receipt gate quarantine corrupt evidence without first
            // replacing its original request with a new expiry decision.
            return Ok(false);
        }
        Err(error) => return Err(error),
    }
    if document
        .scheduled()
        .is_some_and(|proposal| proposal.veto_deadline().is_some())
    {
        return Ok(false);
    }
    Ok(document
        .pending()
        .staged_at
        .checked_add(time::Duration::days(
            crate::proposal_store::PENDING_PROPOSAL_RETENTION_DAYS,
        ))
        .is_some_and(|deadline| now >= deadline)
        && proposal_recovery_is_proven_unapplied(coven_home, conn, document))
}

fn proposal_recovery_is_proven_unapplied(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> bool {
    proposal_recovery_is_proven_unapplied_with_origin(coven_home, conn, document, None)
}

fn proposal_recovery_is_proven_unapplied_with_origin(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
    superseded_origin: Option<TrustedProposalDecisionOrigin>,
) -> bool {
    let Some(applying) = document.decision_state.as_ref() else {
        return true;
    };
    if applying.decision != "approve" {
        return false;
    }
    let pending = document.pending();
    let Some(familiar_id) = human_familiar_id_for_weave(coven_home, pending.familiar_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let Some(config) = ward::WardConfig::load(&workspace).ok().flatten() else {
        return false;
    };
    let proposal_id = pending.id.0.to_string();
    let trusted_approver = match superseded_origin.map(Ok).unwrap_or_else(|| {
        trusted_decision_approver(
            conn,
            &proposal_id,
            document
                .decision_request
                .as_ref()
                .map_or(applying.decision.as_str(), |request| {
                    request.decision.as_str()
                }),
            document.decision_request.as_ref(),
            true,
        )
    }) {
        Ok(origin) => origin,
        Err(_) => return false,
    };
    let Some(intent) = load_proposal_apply_intent(conn, &proposal_id)
        .ok()
        .flatten()
    else {
        return false;
    };
    if intent.state != *applying
        || (trusted_approver.verify_apply_intent_actor()
            && intent.approver.as_deref()
                != trusted_approver
                    .approver()
                    .map(coven_threads_core::WriterId::as_str))
    {
        return false;
    }
    let Ok(version) = proposal_recovery_version(&trusted_approver, applying) else {
        return false;
    };
    let Ok(live_baselines) =
        proposal_recovery_baselines(conn, &familiar_id, pending, applying, version)
    else {
        return false;
    };
    let Ok(commitment) = proposal_recovery_commitment(
        &config,
        document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization_from_writer(&pending.writer),
            baseline_snapshot: &live_baselines,
            identity_context: None,
            require_bound_identity_context: false,
            version,
        },
    ) else {
        return false;
    };
    if commitment != applying.recovery_commitment {
        return false;
    }
    if applying.before_images.len() != pending.edits.len() {
        return false;
    }
    let mut observed = BTreeSet::new();
    for before in &applying.before_images {
        if !observed.insert(before.target.as_str()) {
            return false;
        }
        let Some(resolved) = before.resolved.as_deref() else {
            return false;
        };
        if !pending
            .edits
            .iter()
            .any(|edit| edit.surface.as_str() == before.target)
        {
            return false;
        }
        let Ok(current) = crate::threads_gate::read_surface_if_exists(&workspace, resolved) else {
            return false;
        };
        let before = match before.contents.as_ref() {
            Some(contents) => match contents.to_bytes() {
                Ok(contents) => Some(contents),
                Err(_) => return false,
            },
            None => None,
        };
        if current != before {
            return false;
        }
    }
    true
}

fn proposal_requires_terminal_expiry(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
    now: time::OffsetDateTime,
) -> Result<bool> {
    let path = find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
        .map(|(path, _)| path)
        .or_else(|| {
            find_pending_proposal(coven_home, proposal_id)
                .ok()
                .flatten()
        });
    let Some(path) = path else {
        return Ok(false);
    };
    let Ok(raw) = read_pending_proposal_file(&path) else {
        return Ok(false);
    };
    match ProposalEnvelopeDocument::parse_preflighted(&raw) {
        Ok(document) => proposal_retention_expired(coven_home, conn, &document, now),
        Err(_) => Ok(false),
    }
}

fn proposal_authority_read_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<std::io::Error>())
}

fn decide_threads_proposal_inner(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
    body: Option<&str>,
    revision_required: bool,
    expired: bool,
    decision_actor: Option<&str>,
) -> Result<ApiResponse> {
    maybe_probe_proposal_write_lock(coven_home, proposal_id);
    let _decision_guard = ward_write_audit_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
    let proposal_uuid = match Uuid::parse_str(proposal_id) {
        Ok(uuid) => uuid,
        Err(_) => {
            return json_response(
                404,
                &json!({ "blocked": true, "why": "proposal-not-found" }),
            )
        }
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return json_response(400, &json!({ "blocked": true, "why": "invalid-json" })),
    };
    let note = match payload.get("note") {
        None | Some(Value::Null) => None,
        Some(Value::String(note)) => Some(note.clone()),
        Some(_) => return json_response(400, &json!({ "blocked": true, "why": "invalid-note" })),
    };
    let expected_revision = match payload.get("expectedRevision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision))
            if revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(revision.to_ascii_lowercase())
        }
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-proposal-revision" }),
            )
        }
    };
    let replacement_proposal_id = match payload.get("replacementProposalId") {
        None | Some(Value::Null) => None,
        Some(Value::String(proposal_id)) => match Uuid::parse_str(proposal_id) {
            Ok(proposal_id) => Some(proposal_id),
            Err(_) => {
                return json_response(
                    400,
                    &json!({ "blocked": true, "why": "invalid-replacement-proposal-id" }),
                )
            }
        },
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-replacement-proposal-id" }),
            )
        }
    };
    let replacement_proposal_revision = match payload.get("replacementProposalRevision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision))
            if revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
        {
            Some(revision.to_ascii_lowercase())
        }
        Some(_) => {
            return json_response(
                400,
                &json!({ "blocked": true, "why": "invalid-replacement-proposal-revision" }),
            )
        }
    };
    if replacement_proposal_id.is_some() != replacement_proposal_revision.is_some() {
        return json_response(
            400,
            &json!({ "blocked": true, "why": "invalid-replacement-proposal" }),
        );
    }
    let requested_replacement = match (replacement_proposal_id, replacement_proposal_revision) {
        (Some(proposal_id), Some(proposal_revision)) => Some(ProposalReplacementIntent {
            proposal_id,
            proposal_revision,
        }),
        (None, None) => None,
        _ => unreachable!("guard established replacement intent is complete"),
    };
    if requested_replacement.is_some() && (decision != "reject" || expired) {
        return json_response(
            400,
            &json!({ "blocked": true, "why": "invalid-replacement-proposal" }),
        );
    }
    let proposal_store_path = store_path(coven_home);
    let conn = store::open_store(&proposal_store_path)?;
    reconcile_scheduled_submission_reservations_with_conn(
        coven_home,
        &proposal_store_path,
        &conn,
        Some(proposal_uuid),
    )?;
    let decision_now = crate::threads_clock::now(coven_home)?;
    if let Some(terminal) = proposal_terminal_event(&conn, proposal_id)? {
        store::durable_barrier(&conn)?;
        release_terminal_proposal_reservations(&conn, proposal_uuid)?;
        let matches_request = matches!(
            (decision, terminal.event_type.as_str()),
            ("approve", "proposal_approved")
                | ("reject", "proposal_rejected")
                | ("reject", "proposal_vetoed")
        ) && requested_replacement
            .as_ref()
            .is_none_or(|requested| terminal.replacement.as_ref() == Some(requested));
        cleanup_terminal_proposal_artifacts(coven_home, proposal_uuid)?;
        if !matches_request {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-already-decided",
                    "eventType": terminal.event_type,
                }),
            );
        }
        return json_response(
            200,
            &json!({
                "ok": true,
                "decision": terminal_decision_label(&terminal),
                "proposalId": proposal_id,
                "filesTouched": terminal.files_touched,
                "idempotent": true,
            }),
        );
    }
    if decision_actor == Some(OWNER_LOCAL_DECISION_ACTOR) && decision == "reject" {
        window_recovery::restore_for_review(coven_home, &conn, Some(proposal_id))?;
    }
    let visibility_interrupted = window_recovery::visibility_interrupted(&conn, proposal_id)?;
    if decision == "approve" && visibility_interrupted && decision_actor.is_some() {
        return json_response(
            409,
            &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
        );
    }
    let mut effective_decision = decision;
    let mut effective_expired = expired;
    if !effective_expired
        && proposal_requires_terminal_expiry(coven_home, &conn, proposal_uuid, decision_now)?
    {
        effective_decision = "reject";
        effective_expired = true;
    }
    let (mut audit_reservation, mut claim, reservation_decision) = loop {
        let (existing_claim, proposal_path, inspected_document) =
            inspect_proposal_decision_document(coven_home, proposal_uuid);
        let proposal_found = proposal_path.is_some();
        if let (Some(path), Some(document)) = (proposal_path.as_ref(), inspected_document.as_ref())
        {
            if document.scheduled().is_none()
                && PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
            {
                if let Some(response) =
                    legacy_submission_preflight_response(coven_home, &conn, path, document)?
                {
                    return Ok(response);
                }
            }
        }
        let existing_request = inspected_document
            .as_ref()
            .and_then(|document| document.decision_request.as_ref());
        let write_applied_if_capacity_blocked = (!existing_claim).then_some(false);
        let planned_request = if effective_expired {
            existing_request
                .as_ref()
                .filter(|request| request.expired)
                .is_none()
                .then(|| {
                    inspected_document
                        .as_ref()
                        .map(proposal_expiry_request)
                        .transpose()
                })
                .transpose()?
                .flatten()
        } else if proposal_found && !existing_claim && existing_request.is_none() {
            Some(ProposalDecisionRequest {
                decision: effective_decision.to_string(),
                rationale: note.clone(),
                claimed_at: decision_now,
                expected_revision: expected_revision.clone(),
                revision_required,
                expired: false,
                decision_actor: decision_actor.map(str::to_string),
                replacement_proposal_id: requested_replacement
                    .as_ref()
                    .map(|intent| intent.proposal_id),
                replacement_proposal_revision: requested_replacement
                    .as_ref()
                    .map(|intent| intent.proposal_revision.clone()),
            })
        } else {
            None
        };
        let expiry_purpose = effective_expired
            .then(|| {
                planned_request
                    .as_ref()
                    .or(existing_request.filter(|request| request.expired))
                    .map(|request| bound_proposal_decision_purpose("proposal-expiry", request))
                    .transpose()
            })
            .transpose()?
            .flatten();
        let expiry_transition_prevalidated = inspected_document
            .as_ref()
            .map(|document| bound_proposal_expiry_transition(coven_home, &conn, document))
            .transpose()?
            .flatten()
            .is_some();
        let expiry_recovery_prevalidated = if effective_expired {
            if expiry_transition_prevalidated {
                true
            } else {
                match inspected_document.as_ref() {
                    Some(document) => {
                        anyhow::ensure!(
                            proposal_recovery_is_proven_unapplied(coven_home, &conn, document),
                            "proposal apply recovery is not proven safe for terminal expiry"
                        );
                        true
                    }
                    None => false,
                }
            }
        } else {
            false
        };
        if let Some(expiry_purpose) = expiry_purpose
            .as_deref()
            .filter(|_| planned_request.is_some())
        {
            mark_proposal_reservations_superseded_by_expiry(&conn, proposal_id, expiry_purpose)?;
        }
        let reservation_decision =
            proposal_reservation_decision(effective_decision, effective_expired);
        let reservation_bytes =
            proposal_decision_audit_reservation_bytes(&conn, effective_decision)?;
        let reservation_purpose = proposal_decision_reservation_purpose(
            effective_decision,
            effective_expired,
            decision_actor,
        );
        let reservation_purpose = planned_request
            .as_ref()
            .map(|request| bound_proposal_decision_purpose(reservation_purpose, request))
            .transpose()?
            .unwrap_or_else(|| reservation_purpose.to_string());
        let mut audit_reservation = match store::WardAuditReservation::acquire(
            &conn,
            &proposal_store_path,
            format!("proposal:{proposal_id}:{reservation_decision}"),
            &reservation_purpose,
            reservation_bytes,
        ) {
            Ok(reservation) => reservation,
            Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                let limit = store::ward_audit_capacity_failure(&error)
                    .expect("guard established a typed Ward audit capacity failure");
                return ward_audit_capacity_exceeded_response(
                    limit,
                    write_applied_if_capacity_blocked,
                );
            }
            Err(error) => return Err(error),
        };
        if planned_request.is_some() {
            audit_reservation.replace_purpose(&reservation_purpose)?;
        }
        // The decision claim is file- and directory-synced. Commit the
        // reservation (and its bound purpose) durably first, or power loss can
        // keep the claim while losing the authority a retry must reuse. On
        // failure nothing is published; the reservation drops and is released.
        store::durable_barrier(audit_reservation.connection())?;
        let mut claim = match PendingDecisionClaim::acquire(
            coven_home,
            proposal_uuid,
            PendingDecisionClaimRequest {
                audit_conn: &conn,
                decision: effective_decision,
                expired: effective_expired,
                new_request: planned_request.as_ref(),
                expiry_recovery_prevalidated,
                now: decision_now,
            },
        ) {
            Ok(Some(claim)) => claim,
            Ok(None) => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    404,
                    &json!({ "blocked": true, "why": "proposal-not-found" }),
                );
            }
            Err(error)
                if error
                    .downcast_ref::<ProposalDecisionRequestPossiblyPersisted>()
                    .is_some() =>
            {
                if let Some(limit) = crate::proposal_store::quota_failure(&error) {
                    audit_reservation.finish()?;
                    return proposal_quota_exceeded_response(limit);
                }
                if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                    audit_reservation.finish()?;
                    return ward_apply_too_large_response(limit);
                }
                audit_reservation.preserve()?;
                return Err(error);
            }
            Err(error)
                if !effective_expired
                    && error.downcast_ref::<ProposalExpiredBeforeClaim>().is_some() =>
            {
                audit_reservation.release_if_unneeded()?;
                effective_decision = "reject";
                effective_expired = true;
                continue;
            }
            Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
                let limit = ward::ward_edit_budget_failure(&error)
                    .expect("guard established a typed Ward edit-budget failure");
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
                let limit = crate::proposal_store::quota_failure(&error)
                    .expect("guard established a typed pending proposal quota failure");
                audit_reservation.release_if_unneeded()?;
                return proposal_quota_exceeded_response(limit);
            }
            Err(error)
                if error
                    .chain()
                    .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some()) =>
            {
                audit_reservation.release_if_unneeded()?;
                return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
            }
            Err(error) if error.to_string().contains("already claimed") => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    409,
                    &json!({ "blocked": true, "why": "proposal-decision-in-progress" }),
                );
            }
            Err(error) if error.downcast_ref::<ProposalRevisionMismatch>().is_some() => {
                audit_reservation.release_if_unneeded()?;
                return json_response(
                    409,
                    &json!({ "blocked": true, "why": "proposal-revision-mismatch" }),
                );
            }
            Err(error) => return Err(error),
        };
        if effective_expired {
            claim.preserve();
            if !claim.request_preexisting || audit_reservation.reused_existing() {
                audit_reservation.preserve_if_unfinished();
                release_superseded_proposal_reservations(&conn, proposal_uuid)?;
            }
        }
        break (audit_reservation, claim, reservation_decision);
    };
    let decision = effective_decision;
    let expired = effective_expired;
    if claim.recovery {
        claim.preserve();
        if audit_reservation.reused_existing() {
            audit_reservation.preserve_if_unfinished();
        }
    }
    let raw = match read_pending_proposal_file(&claim.path) {
        Ok(raw) => raw,
        Err(error) if ward::ward_edit_budget_failure(&error).is_some() => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("guard established a typed Ward proposal limit");
            audit_reservation.release_if_unneeded()?;
            return ward_apply_too_large_response(limit);
        }
        Err(error) if crate::proposal_store::quota_failure(&error).is_some() => {
            let limit = crate::proposal_store::quota_failure(&error)
                .expect("guard established a typed pending proposal quota failure");
            audit_reservation.release_if_unneeded()?;
            return proposal_quota_exceeded_response(limit);
        }
        Err(error)
            if error
                .chain()
                .any(|cause| cause.downcast_ref::<serde_json::Error>().is_some()) =>
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!("reading proposal decision claim {}", claim.path.display())
            })
        }
    };
    let mut document = match ProposalEnvelopeDocument::parse_preflighted(&raw) {
        Ok(document) => document,
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                audit_reservation.release_if_unneeded()?;
                return ward_apply_too_large_response(limit);
            }
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    drop(raw);
    if document.pending().id.0 != proposal_uuid {
        audit_reservation.release_if_unneeded()?;
        return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
    }
    let mut opened_window_rejection = None;
    let mut auto_regression_rejection = None;
    // Unknown legacy lanes still reach the existing corrupt-envelope handler below.
    if document.scheduled().is_some()
        || PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
    {
        match validate_proposal_submission_document(coven_home, &conn, &document) {
            Ok(ScheduledSubmissionValidation::Verified) => {}
            Ok(ScheduledSubmissionValidation::Reject(
                ScheduledSubmissionRejection::OpenedWindow(proof),
            )) => {
                opened_window_rejection = Some(proof);
            }
            Ok(ScheduledSubmissionValidation::Reject(
                ScheduledSubmissionRejection::AutoRegression(proof),
            )) => {
                auto_regression_rejection = Some(proof);
            }
            Err(error)
                if error
                    .downcast_ref::<HistoricalDecisionReviewRequired>()
                    .is_some() =>
            {
                if document.decision_state.is_none() && document.scheduled().is_some() {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    claim.preserve();
                    audit_reservation.preserve()?;
                }
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-decision-review-required",
                        "proposalId": proposal_id,
                        "terminal": false,
                        "error": error.to_string(),
                    }),
                );
            }
            Err(error) if invalid_scheduled_submission_authority(&error) => {
                let claim_path = claim.path.clone();
                claim.preserve();
                audit_reservation.release_if_unneeded()?;
                let quarantine = crate::proposal_store::quarantine(
                    coven_home,
                    &claim_path,
                    "submission-receipt",
                )?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-submission-receipt-invalid",
                        "proposalId": proposal_id,
                        "quarantined": true,
                        "quarantinePath": quarantine.map(|path| path.display().to_string()),
                        "error": error.to_string(),
                    }),
                );
            }
            Err(error) => {
                if !claim.recovery && !claim.request_preexisting {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    audit_reservation.preserve_if_unfinished();
                }
                return Err(error);
            }
        }
    }
    let Some(review_kind) = PendingReviewKind::from_stored_value(document.review_kind.as_deref())
    else {
        let opened_window = proposal_window_context(&conn, proposal_id)?;
        if document.decision_state.is_some() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "recovery-corrupt",
                "proposal-recovery-corrupt",
                "applied recovery state is corrupt",
            );
        } else if let Some(opened) = opened_window.as_ref() {
            let approval_path_label = document
                .scheduled()
                .map(|proposal| proposal.classification().approval_path.display_label())
                .unwrap_or("familiar_review");
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                document.pending(),
                opened,
                approval_path_label,
                None,
                None,
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-corrupt",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        } else {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    let durable_request = document.decision_request.take();
    if let Err(error) = maybe_fail_proposal_decision(
        ProposalDecisionFailpoint::ClaimBeforeValidation,
        proposal_id,
    ) {
        audit_reservation.preserve_if_unfinished();
        return Err(error);
    }
    if durable_request
        .as_ref()
        .is_some_and(|request| request.decision != decision)
    {
        if claim.recovery && decision_actor.is_none() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-request-conflict",
                "proposal-recovery-corrupt",
                "applying recovery request conflicts with its claimed decision",
            );
        }
        audit_reservation.release_if_unneeded()?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-decision-conflict" }),
        );
    }
    if claim.request_preexisting && !audit_reservation.reused_existing() {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "decision-origin",
            "proposal-decision-origin-invalid",
            "persisted decision request had no pre-existing durable authority",
        );
    }
    if durable_request.is_some() {
        audit_reservation.preserve_if_unfinished();
    }
    let request_is_expiry = expired
        || durable_request
            .as_ref()
            .is_some_and(|request| request.expired);
    if let Some(request) = durable_request.as_ref() {
        if !request_is_expiry && note.is_some() && note != request.rationale {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
        if !request_is_expiry
            && expected_revision.is_some()
            && expected_revision != request.expected_revision
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
        if !request_is_expiry
            && requested_replacement.is_some()
            && requested_replacement != request.replacement_intent()
        {
            audit_reservation.release_if_unneeded()?;
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-recovery-request-conflict" }),
            );
        }
    }
    let expired = durable_request
        .as_ref()
        .map(|request| request.expired)
        .unwrap_or(expired);
    let note = durable_request
        .as_ref()
        .map(|request| request.rationale.clone())
        .unwrap_or(note);
    let replacement_intent = durable_request
        .as_ref()
        .and_then(ProposalDecisionRequest::replacement_intent)
        .or(requested_replacement);
    let applying_state = document.decision_state.take();
    if applying_state.is_some() {
        claim.preserve();
    }
    // Revision/replacement cleanup must not discard an unauthenticated request
    // and its bound reservation before decision-origin evidence is checked.
    let decision_origin = match trusted_decision_approver(
        &conn,
        proposal_id,
        &reservation_decision,
        durable_request.as_ref(),
        applying_state.is_some(),
    ) {
        Ok(origin) => origin,
        Err(error)
            if error
                .downcast_ref::<HistoricalDecisionReviewRequired>()
                .is_some() =>
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                claim.preserve();
                audit_reservation.preserve()?;
            }
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-decision-review-required",
                    "proposalId": proposal_id,
                    "terminal": false,
                    "error": error.to_string(),
                }),
            );
        }
        Err(error) if invalid_proposal_decision_origin(&error) => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "decision-origin",
                "proposal-decision-origin-invalid",
                &error.to_string(),
            );
        }
        Err(error) => {
            claim.preserve();
            audit_reservation.preserve()?;
            return Err(error);
        }
    };
    let phase5_shape = document.scheduled().is_some();
    let actual_revision = document.revision()?;
    if let Some(request) = durable_request.as_ref() {
        if !request.expired
            && request
                .expected_revision
                .as_ref()
                .is_some_and(|expected| expected != &actual_revision)
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "applying-revision-conflict",
                    "proposal-recovery-corrupt",
                    "applying recovery revision conflicts with its durable request",
                );
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-revision-mismatch" }),
            );
        }
        if !request.expired
            && phase5_shape
            && request.revision_required
            && request.expected_revision.is_none()
        {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "applying-revision-missing",
                    "proposal-recovery-corrupt",
                    "applying recovery request lacks its required revision",
                );
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-revision-required" }),
            );
        }
    };
    let scheduled = document.scheduled();
    let pending = document.pending();
    let claimed_at = durable_request
        .as_ref()
        .map(|request| request.claimed_at)
        .unwrap_or(decision_now);
    let restored_deadline = scheduled
        .and_then(|s| s.veto_deadline())
        .filter(|deadline| visibility_interrupted && claimed_at >= *deadline);
    if let Some(replacement) = replacement_intent.as_ref() {
        match validate_superseding_replacement(
            coven_home,
            &conn,
            &document,
            review_kind,
            replacement,
            restored_deadline.map(|deadline| (deadline, claimed_at)),
        ) {
            Ok(()) => {}
            Err(why) => {
                audit_reservation.release_if_unneeded()?;
                if claim.request_preexisting {
                    claim.preserve();
                } else if applying_state.is_none() {
                    claim.restore_pending(&document)?;
                } else {
                    claim.preserve();
                }
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": why,
                        "proposalId": proposal_id,
                        "replacementProposalId": replacement.proposal_id.to_string(),
                    }),
                );
            }
        }
    }
    // The pinned audit contract requires a nonempty approver on human paths.
    // This reserved sentinel records absence of historical attribution, not a
    // human or the proposal writer; approval detail also marks it as unknown.
    let historical_unknown_actor = matches!(
        decision_origin,
        TrustedProposalDecisionOrigin::Legacy | TrustedProposalDecisionOrigin::HistoricalRequest
    )
    .then(|| coven_threads_core::WriterId::new(HISTORICAL_UNKNOWN_DECISION_ACTOR));
    let decision_approver = decision_origin
        .approver()
        .or(historical_unknown_actor.as_ref());
    if let Some(proof) = opened_window_rejection {
        claim.preserve();
        append_open_window_revalidation_failure(
            &conn,
            pending,
            &proof.opened,
            &proof.approval_path_label,
            decision_approver,
            note.as_deref(),
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-window-state-inconsistent",
                "proposalId": proposal_id,
                "terminal": true,
            }),
        );
    }
    if let Some(proof) = auto_regression_rejection {
        let window_close = scheduled_rejection_window_close(
            scheduled,
            proof.close_reason,
            Some(false),
            note.as_deref(),
        );
        let targets = pending
            .edits
            .iter()
            .map(|edit| edit.surface.as_str().to_string())
            .collect::<Vec<_>>();
        claim.preserve();
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &proof.familiar_id,
                weave_hash: &proof.weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: window_close
                    .as_ref()
                    .map_or(proof.why, |close| close.reason.tag()),
                approval_rationale: note.as_deref(),
                approval_path_label: scheduled
                    .context("AUTO refusal has scheduled authority")?
                    .classification()
                    .approval_path
                    .display_label(),
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true, "why": proof.why, "proposalId": proposal_id, "terminal": true,
            }),
        );
    }
    if decision == "approve"
        && matches!(&decision_origin, TrustedProposalDecisionOrigin::Automatic)
        && scheduled.is_none_or(|proposal| {
            matches!(
                &proposal.classification().approval_path,
                coven_threads_core::ApprovalPath::HumanApproval
                    | coven_threads_core::ApprovalPath::HumanApprovalWithRationale
            )
        })
    {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "decision-origin",
            "proposal-decision-origin-invalid",
            "automatic approval cannot satisfy a human-only approval path",
        );
    }
    let verify_apply_intent_actor = decision_origin.verify_apply_intent_actor();
    if decision == "approve" {
        if let Err(error) = ward::validate_staged_edit_budget(&pending.edits) {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                if applying_state.is_none() {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                } else {
                    audit_reservation.release_if_unneeded()?;
                }
                return ward_apply_too_large_response(limit);
            }
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                audit_reservation.release_if_unneeded()?;
            }
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    }
    let note = if let Some(applying) = applying_state.as_ref() {
        if applying.decision != decision {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-decision-conflict",
                "proposal-recovery-corrupt",
                "applying recovery decision conflicts with its durable request",
            );
        }
        if note != applying.rationale {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "applying-rationale-conflict",
                "proposal-recovery-corrupt",
                "applying recovery rationale conflicts with its durable request",
            );
        }
        applying.rationale.clone()
    } else {
        note
    };
    let approval_path_label = scheduled
        .map(|proposal| proposal.classification().approval_path.display_label())
        .unwrap_or("human_review");
    let mut opened_window = proposal_window_context(&conn, proposal_id)?;
    if scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some())
        && opened_window.is_none()
    {
        ensure_proposal_window_opened_audit_with_conn(
            coven_home,
            &conn,
            scheduled.expect("guard established scheduled proposal"),
            document.identity_evidence,
            document.auto_regression_evidence,
            decision_now,
        )?;
        opened_window = proposal_window_context(&conn, proposal_id)?;
    }
    let familiar_result = human_familiar_id_for_weave(coven_home, pending.familiar_id);
    let familiar_read_failed = familiar_result
        .as_ref()
        .is_err_and(proposal_authority_read_failure);
    let familiar_id = match familiar_result {
        Ok(Some(familiar_id)) => familiar_id,
        Ok(None) | Err(_) if applying_state.is_some() && !familiar_read_failed => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "familiar-unavailable",
                "proposal-recovery-familiar-unavailable",
                "interrupted apply has no readable live familiar authority",
            );
        }
        Ok(None) | Err(_)
            if opened_window.is_some() && applying_state.is_none() && !familiar_read_failed =>
        {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-familiar-missing",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Ok(None) => {
            if claim.request_preexisting {
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "proposal-familiar-missing" }),
            );
        }
        Err(error) => {
            if durable_request.is_some() || applying_state.is_some() {
                claim.preserve();
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return Err(error);
        }
    };
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config_result = ward::WardConfig::load(&workspace);
    let config_read_failed = config_result
        .as_ref()
        .is_err_and(proposal_authority_read_failure);
    let config = match config_result {
        Ok(Some(config)) => config,
        Ok(None) | Err(_) if applying_state.is_some() && !config_read_failed => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "ward-unavailable",
                "proposal-recovery-ward-unavailable",
                "interrupted apply has no readable live Ward authority",
            );
        }
        Ok(None) | Err(_)
            if opened_window.is_some() && applying_state.is_none() && !config_read_failed =>
        {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "ward-not-configured",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Ok(None) => {
            if claim.request_preexisting {
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return json_response(
                409,
                &json!({ "blocked": true, "why": "ward-not-configured" }),
            );
        }
        Err(error) => {
            if durable_request.is_some() || applying_state.is_some() {
                claim.preserve();
                audit_reservation.preserve_if_unfinished();
            } else {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            }
            return Err(error);
        }
    };
    if scheduled.is_none_or(|proposal| proposal.veto_deadline().is_none())
        && applying_state.is_some()
        && opened_window.is_some()
    {
        return quarantine_proposal_recovery_claim(
            coven_home,
            &mut claim,
            audit_reservation,
            proposal_id,
            "window-state-inconsistent",
            "proposal-recovery-window-state-inconsistent",
            "applied recovery state conflicts with an opened veto window",
        );
    } else if scheduled.is_none_or(|proposal| proposal.veto_deadline().is_none()) {
        if let Some(opened) = opened_window.as_ref() {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened,
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-window-state-inconsistent",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
    }
    let authorization = authorization_from_writer(&pending.writer);
    let edits = match staged_edits_to_ward_edits(pending) {
        Ok(edits) => edits,
        Err(_) => {
            audit_reservation.release_if_unneeded()?;
            return json_response(409, &json!({ "blocked": true, "why": "proposal-corrupt" }));
        }
    };
    let targets: Vec<String> = edits.iter().map(|edit| edit.target.clone()).collect();
    let ward = match ward::Ward::new(&workspace, config.clone()) {
        Ok(ward) => ward,
        Err(error) if applying_state.is_some() => {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "ward-invalid",
                "proposal-recovery-ward-invalid",
                &format!("interrupted apply cannot reconstruct live Ward authority: {error:#}"),
            );
        }
        Err(_error) if opened_window.is_some() && applying_state.is_none() => {
            claim.preserve();
            append_open_window_revalidation_failure(
                &conn,
                pending,
                opened_window
                    .as_ref()
                    .expect("guard established opened window context"),
                approval_path_label,
                decision_approver,
                note.as_deref(),
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-revalidation-failed",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Err(error) => return Err(error),
    };
    let adjudication = ward.evaluate(&ward::Proposal {
        targets: targets.clone(),
        authorization: authorization.clone(),
    });
    let protected_targets = protected_proposal_targets(&adjudication, &ward)?;
    if !protected_targets.is_empty() {
        if applying_state.is_some() {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "protected-target",
                "protected-proposal-recovery-quarantined",
                "applied recovery target is now protected",
            );
        }
        let state_result = crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &protected_targets,
            false,
            decision_now,
            Some(&pending.writer),
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref(),
        )?;
        let window_was_opened: bool = conn.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM ward_audit
                WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'
            )",
            [proposal_id],
            |row| row.get(0),
        )?;
        let window_close =
            window_was_opened.then_some(coven_threads_core::ProposalWindowCloseAuditDetail {
                reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
                replay_hash_matched: Some(false),
                rationale: Some("protected-target-not-proposable".to_string()),
            });
        claim.preserve();
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: &weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: "protected-target-not-proposable",
                approval_rationale: note.as_deref(),
                approval_path_label,
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.consume()?;
        if decision == "reject" {
            return json_response(
                200,
                &json!({
                    "ok": true,
                    "decision": "rejected",
                    "why": "protected-target-not-proposable",
                    "proposalId": proposal_id,
                    "targets": protected_targets,
                    "terminal": true,
                }),
            );
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "protected-target-not-proposable",
                "proposalId": proposal_id,
                "targets": protected_targets,
                "terminal": true,
            }),
        );
    }
    // An unscheduled authority-lane proposal binds its approval to the stored
    // writer label, and that label is the client-asserted
    // `principalKeyFingerprint` string, not a verified signature. No supported
    // intake stages this lane, so a new approval is refused outright. The
    // proposal stays pending: the owner can still reject it, and retention
    // expiry still applies. Recovery of an apply that already began is not
    // affected.
    if decision == "approve"
        && applying_state.is_none()
        && review_kind == PendingReviewKind::Authority
        && scheduled.is_none()
    {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "legacy-authority-approval-unsupported",
                "proposalId": proposal_id,
            }),
        );
    }
    let decision_semantics = match proposal_decision_semantics(
        scheduled,
        decision,
        note.as_deref(),
        claimed_at,
        expired,
        replacement_intent.is_some(),
        visibility_interrupted && decision_origin.approver().is_some(),
    ) {
        Ok(semantics) => semantics,
        Err(reason) => {
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                audit_reservation.release_if_unneeded()?;
            }
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": reason,
                    "proposalId": proposal_id,
                }),
            );
        }
    };
    let coherence_evidence = (review_kind == PendingReviewKind::Coherence).then(|| {
        coherence_decision_evidence(document.probes.as_deref(), &workspace, &config, pending)
    });
    let probe_summary = if review_kind == PendingReviewKind::Coherence {
        if let Some(applying) = applying_state.as_ref() {
            let Some(summary) = applying.probe_summary.clone() else {
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-recovery-intent-unverifiable",
                        "proposalId": proposal_id,
                    }),
                );
            };
            Some(summary)
        } else {
            coherence_evidence
                .as_ref()
                .map(|evidence| evidence.summary.clone())
        }
    } else {
        None
    };
    if decision == "approve" && applying_state.is_none() {
        if let Some(evidence) = coherence_evidence.as_ref() {
            if evidence.validation != crate::ward_probes::ProbeEvidenceValidation::Valid {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
                let reason = evidence
                    .degraded_reason
                    .unwrap_or("proposal-probes-inconsistent");
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": reason,
                        "proposalId": proposal_id,
                        "reviewKind": review_kind.as_str(),
                        "probeSummary": evidence.summary,
                        "probeEvidenceDegraded": { "reason": reason },
                    }),
                );
            }
        }
    }
    if let Some(terminal) = proposal_terminal_event(&conn, proposal_id)? {
        store::durable_barrier(&conn)?;
        let matches_request = matches!(
            (decision, terminal.event_type.as_str()),
            ("approve", "proposal_approved")
                | ("reject", "proposal_rejected")
                | ("reject", "proposal_vetoed")
        ) && replacement_intent
            .as_ref()
            .is_none_or(|requested| terminal.replacement.as_ref() == Some(requested));
        audit_reservation.finish()?;
        release_terminal_proposal_reservations(&conn, proposal_uuid)?;
        claim.consume()?;
        if !matches_request {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-already-decided",
                    "eventType": terminal.event_type,
                }),
            );
        }
        return json_response(
            200,
            &json!({
                "ok": true,
                "decision": terminal_decision_label(&terminal),
                "proposalId": proposal_id,
                "filesTouched": terminal.files_touched,
                "idempotent": true,
            }),
        );
    }
    let verified_recovery = if let Some(applying) = applying_state.as_ref() {
        let recorded_intent = match load_proposal_apply_intent(&conn, proposal_id) {
            Ok(Some(intent)) => intent,
            Ok(None) => {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "apply-intent",
                    "proposal-recovery-intent-unverifiable",
                    "interrupted apply is missing its append-only intent",
                );
            }
            Err(error) if invalid_proposal_apply_intent(&error) => {
                return quarantine_proposal_recovery_claim(
                    coven_home,
                    &mut claim,
                    audit_reservation,
                    proposal_id,
                    "apply-intent",
                    "proposal-recovery-intent-unverifiable",
                    "interrupted apply carries malformed append-only intent",
                );
            }
            Err(error) => return Err(error),
        };
        let actor_matches = !verify_apply_intent_actor
            || recorded_intent.approver.as_deref()
                == decision_approver.map(coven_threads_core::WriterId::as_str);
        if !actor_matches {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "decision-actor",
                "proposal-recovery-decision-actor-invalid",
                "interrupted apply decision actor diverges from its durable intent",
            );
        }
        if recorded_intent.state != *applying {
            return quarantine_proposal_recovery_claim(
                coven_home,
                &mut claim,
                audit_reservation,
                proposal_id,
                "apply-intent",
                "proposal-recovery-intent-unverifiable",
                "interrupted apply state diverges from its append-only intent",
            );
        }
        let version = proposal_recovery_version(&decision_origin, applying)?;
        let live_baselines =
            proposal_recovery_baselines(&conn, &familiar_id, pending, applying, version)?;
        let recovery_commitment = proposal_recovery_commitment(
            &config,
            &document,
            ProposalRecoveryContext {
                coven_home,
                workspace: &workspace,
                familiar_id: &familiar_id,
                authorization: &authorization,
                baseline_snapshot: &live_baselines,
                identity_context: None,
                require_bound_identity_context: false,
                version,
            },
        )?;
        if applying.recovery_commitment != recovery_commitment {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        if adjudication.is_blocked() {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-revalidation-failed",
                    "proposalId": proposal_id,
                }),
            );
        }
        Some((version, live_baselines))
    } else {
        None
    };
    let coherence_rejection = review_kind == PendingReviewKind::Coherence && decision == "reject";
    let coherence_revalidation_failed =
        review_kind == PendingReviewKind::Coherence
            && decision == "approve"
            && (!adjudication.decisions.iter().any(|decision| {
                matches!(decision.verdict, ward::Verdict::RequiresCoherenceReview)
            }) || adjudication.decisions.iter().any(|decision| {
                matches!(
                    decision.verdict,
                    ward::Verdict::AuthorizedProtectedChange | ward::Verdict::Blocked { .. }
                )
            }));
    if coherence_revalidation_failed {
        let state_result = crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref().filter(|_| applying_state.is_none()),
        )?;
        if applying_state.is_none()
            && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some())
        {
            claim.preserve();
            let window_close = scheduled_rejection_window_close(
                scheduled,
                coven_threads_core::WindowCloseReason::RevalidationFailed,
                Some(false),
                note.as_deref(),
            );
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: &weave_hash,
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
        } else {
            append_proposal_refusal_audit(
                &conn,
                proposal_id,
                &familiar_id,
                &weave_hash,
                decision_approver,
                &targets,
                pending.channel,
                decision_now,
            )?;
            if applying_state.is_none() {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
            } else {
                claim.preserve();
                audit_reservation.release_if_unneeded()?;
            }
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-revalidation-failed",
                "proposalId": proposal_id,
                "reviewKind": review_kind.as_str(),
                "terminal": applying_state.is_none()
                    && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some()),
            }),
        );
    }
    if scheduled.is_some()
        && applying_state.is_none()
        && adjudication.is_blocked()
        && !coherence_rejection
    {
        let state_result = crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
            Some(&pending.writer),
        );
        let weave_hash = revalidation_failure_weave_hash(
            coven_home,
            proposal_id,
            state_result,
            opened_window.as_ref(),
        )?;
        claim.preserve();
        let window_close = scheduled_rejection_window_close(
            scheduled,
            coven_threads_core::WindowCloseReason::RevalidationFailed,
            Some(false),
            note.as_deref(),
        );
        append_proposal_decision_audit(
            &conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalRejected,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: &weave_hash,
                approver: decision_approver,
                files_touched: &targets,
                decision: window_close
                    .as_ref()
                    .map_or("proposal-live-adjudication-failed", |close| {
                        close.reason.tag()
                    }),
                approval_rationale: note.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: window_close.as_ref(),
                channel: pending.channel,
            },
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.consume()?;
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-live-adjudication-failed",
                "proposalId": proposal_id,
                "terminal": true,
            }),
        );
    }
    if adjudication.is_blocked() && !coherence_rejection {
        let state = crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        )?;
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }
    let gated_targets: Vec<String> = if review_kind == PendingReviewKind::Coherence {
        Vec::new()
    } else {
        adjudication
            .decisions
            .iter()
            .filter(|d| {
                !d.verdict.is_blocked()
                    && matches!(d.tier, ward::Tier::Protected | ward::Tier::Reviewed)
            })
            .map(|d| d.resolved.clone())
            .collect()
    };
    let state_result = if review_kind == PendingReviewKind::Coherence || gated_targets.is_empty() {
        crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &[],
            false,
            decision_now,
        )
    } else if scheduled.is_some() {
        crate::threads_gate::build_weave_state_for_writer_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &gated_targets,
            false,
            decision_now,
            Some(&pending.writer),
        )
    } else {
        crate::threads_gate::build_weave_state_at(
            &conn,
            &familiar_id,
            &workspace,
            &config,
            &gated_targets,
            false,
            decision_now,
        )
    };
    let state = match state_result {
        Ok(state) => state,
        Err(_error)
            if applying_state.is_none()
                && scheduled.is_some_and(|proposal| proposal.veto_deadline().is_some()) =>
        {
            let weave_hash = proposal_window_opened_weave_hash(&conn, proposal_id)?
                .context("opened proposal window is missing its committed weave hash")?;
            let window_close = scheduled_rejection_window_close(
                scheduled,
                coven_threads_core::WindowCloseReason::RevalidationFailed,
                Some(false),
                note.as_deref(),
            );
            claim.preserve();
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: &weave_hash,
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-evidence-replay-failed",
                    "proposalId": proposal_id,
                    "terminal": true,
                }),
            );
        }
        Err(error) => return Err(error),
    };
    let identity_context = crate::ward_identity::candidate_identity_context(
        coven_home,
        &familiar_id,
        &workspace,
        &config,
        &edits,
        &authorization,
        Some(&adjudication.decisions),
    );
    if decision == "approve"
        && review_kind == PendingReviewKind::Authority
        && gated_targets.is_empty()
        && scheduled.is_none()
    {
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }

    if decision == "reject" {
        claim.preserve();
        // The upstream rejection detail schema is reserved for veto-window
        // closure. Keep the terminal row canonical; coherence probe evidence
        // remains available in the decision response (approval details permit
        // additive fields and carry it durably there).
        append_proposal_decision_audit_with_evidence(
            &conn,
            ProposalDecisionAudit {
                event_type: decision_semantics.rejection_event,
                proposal_id,
                familiar_id: &familiar_id,
                weave_hash: state.weave.weave_hash(),
                approver: (!expired).then_some(decision_approver).flatten(),
                files_touched: &targets,
                decision: decision_semantics.rejection_decision,
                approval_rationale: note.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: decision_semantics.window_close.as_ref(),
                channel: pending.channel,
            },
            None,
            replacement_intent.as_ref(),
            decision_now,
        )?;
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        let mut response = json!({
            "ok": true,
            "decision": decision_semantics.rejection_decision,
            "proposalId": proposal_id,
            "filesTouched": targets,
            "note": note,
        });
        if expired {
            response
                .as_object_mut()
                .expect("proposal rejection response is an object")
                .insert("expired".to_string(), json!(true));
        }
        if let Some(summary) = probe_summary.as_ref() {
            let object = response
                .as_object_mut()
                .expect("proposal decision response is an object");
            object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
            object.insert("probeSummary".to_string(), json!(summary));
            if let Some(reason) = coherence_evidence
                .as_ref()
                .and_then(|evidence| evidence.degraded_reason)
            {
                object.insert(
                    "probeEvidenceDegraded".to_string(),
                    json!({ "reason": reason }),
                );
            }
        }
        return json_response(200, &response);
    }

    let identity_rejection =
        crate::ward_identity::candidate_rejection(&config, identity_context.as_ref())?;
    let identity_failure = if identity_rejection.is_some() {
        Some((
            "proposal-revalidation-failed",
            coven_threads_core::WindowCloseReason::RevalidationFailed,
        ))
    } else if crate::ward_identity::candidate_binding(&config, identity_context.as_ref())?
        != document.identity_evidence
    {
        Some((
            "proposal-identity-evidence-diverged",
            coven_threads_core::WindowCloseReason::EvidenceDiverged,
        ))
    } else {
        None
    };
    let auto_failure = revalidate_auto_regression(&conn, &config, &document).err();
    if let Some((reason, close_reason)) = identity_failure.or(auto_failure) {
        if visibility_interrupted
            && close_reason != coven_threads_core::WindowCloseReason::EvidenceDiverged
        {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(
                409,
                &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
            );
        }
        if scheduled.is_some() && applying_state.is_none() {
            let window_close = scheduled_rejection_window_close(
                scheduled,
                close_reason,
                Some(false),
                note.as_deref(),
            );
            claim.preserve();
            append_proposal_decision_audit(
                &conn,
                ProposalDecisionAudit {
                    event_type: coven_threads_core::AuditEventType::ProposalRejected,
                    proposal_id,
                    familiar_id: &familiar_id,
                    weave_hash: state.weave.weave_hash(),
                    approver: decision_approver,
                    files_touched: &targets,
                    decision: window_close
                        .as_ref()
                        .map_or(reason, |close| close.reason.tag()),
                    approval_rationale: note.as_deref(),
                    approval_path_label: &decision_semantics.approval_path_label,
                    window_close: window_close.as_ref(),
                    channel: pending.channel,
                },
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.consume()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": reason,
                    "proposalId": proposal_id,
                    "terminal": true,
                    "verdict": identity_rejection,
                }),
            );
        }
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        if applying_state.is_some() {
            claim.preserve();
            audit_reservation.preserve()?;
        } else {
            audit_reservation.finish()?;
            claim.restore_pending(&document)?;
        }
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": reason,
                "proposalId": proposal_id,
                "verdict": identity_rejection,
            }),
        );
    }

    if applying_state.is_none() {
        if let Some(scheduled) = scheduled {
            let live_tier_escalated = adjudication.decisions.iter().any(|decision| {
                ward_tier_number(decision.tier) < scheduled.classification().path_tier_floor
            });
            let rejection = if live_tier_escalated {
                Some("proposal-live-tier-escalated")
            } else if let Err(reason) =
                revalidate_scheduled_materialized_before(&workspace, scheduled)
            {
                Some(reason)
            } else {
                revalidate_scheduled_approval_policy(&config, scheduled).err()
            };
            if let Some(reason) = rejection {
                if visibility_interrupted
                    && matches!(
                        reason,
                        "proposal-evidence-replay-failed" | "proposal-live-approval-policy-invalid"
                    )
                {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                    return json_response(
                        409,
                        &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
                    );
                }
                claim.preserve();
                let close_reason = if reason == "proposal-evidence-diverged" {
                    coven_threads_core::WindowCloseReason::EvidenceDiverged
                } else {
                    coven_threads_core::WindowCloseReason::RevalidationFailed
                };
                let window_close = scheduled_rejection_window_close(
                    Some(scheduled),
                    close_reason,
                    Some(false),
                    note.as_deref(),
                );
                append_proposal_decision_audit(
                    &conn,
                    ProposalDecisionAudit {
                        event_type: coven_threads_core::AuditEventType::ProposalRejected,
                        proposal_id,
                        familiar_id: &familiar_id,
                        weave_hash: state.weave.weave_hash(),
                        approver: decision_approver,
                        files_touched: &targets,
                        decision: window_close
                            .as_ref()
                            .map_or(reason, |close| close.reason.tag()),
                        approval_rationale: note.as_deref(),
                        approval_path_label: &decision_semantics.approval_path_label,
                        window_close: window_close.as_ref(),
                        channel: pending.channel,
                    },
                    decision_now,
                )?;
                audit_reservation.finish()?;
                claim.consume()?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": reason,
                        "proposalId": proposal_id,
                        "terminal": true,
                    }),
                );
            }
        }
    }

    // Replay can establish a rejection. A matching replay cannot establish
    // continuous visibility during file loss or authorize a recovered write.
    if visibility_interrupted {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return json_response(
            409,
            &json!({"blocked": true, "why": "proposal-window-visibility-interrupted", "terminal": false}),
        );
    }
    if !ward::supports_atomic_approved_writes() {
        return json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-atomic-commit-unsupported",
                "proposalId": proposal_id,
            }),
        );
    }
    if let Some(applying) = applying_state {
        let expected_resolved = match verify_recoverable_apply_state(
            &workspace,
            pending,
            &applying,
            &adjudication.decisions,
        ) {
            Ok(expected_resolved) => expected_resolved,
            Err(error) => {
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-recovery-surface-diverged",
                        "proposalId": proposal_id,
                        "error": error.to_string(),
                    }),
                )
            }
        };
        let expected_before = proposal_expected_before(&applying)?;
        let (version, expected_baselines) = verified_recovery
            .as_ref()
            .context("applying state lost its verified recovery evidence")?;
        let recovery_authorization = recovery_authorization(proposal_id, &authorization);
        if !ward_config_is_unchanged(&workspace, &config)? {
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        if let Err(error) = pause_threads_final_commit_fixture(coven_home) {
            claim.preserve();
            audit_reservation.preserve()?;
            return Err(error);
        }
        // Old intents and retries must cross the same evidence/file barriers as
        // a fresh approval before recovery can change any protected target.
        claim.preserve();
        audit_reservation.preserve_if_unfinished();
        store::durable_barrier(&conn)?;
        crate::proposal_store::sync_existing(&claim.path)?;
        let (report, apply_cleanup_error) = {
            let mut final_authority_check = || {
                ensure_proposal_final_authority_unchanged(
                    &conn,
                    &config,
                    &document,
                    ProposalRecoveryContext {
                        coven_home,
                        workspace: &workspace,
                        familiar_id: &familiar_id,
                        authorization: &authorization,
                        baseline_snapshot: expected_baselines,
                        identity_context: None,
                        require_bound_identity_context: false,
                        version: *version,
                    },
                    &applying.recovery_commitment,
                )
            };
            match apply_after_review_approval(
                &ward,
                review_kind,
                &edits,
                &recovery_authorization,
                ApprovedApplyContext {
                    scheduled,
                    expected_before: &expected_before,
                    expected_resolved: &expected_resolved,
                },
                ward::ApprovedApplyMode::Recovery,
                Some(&mut final_authority_check),
            ) {
                Ok(report) => (report, None),
                Err(error) => {
                    if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                        return ward_apply_too_large_response(limit);
                    }
                    match ward::approved_apply_failure(&error).cloned() {
                        Some(ward::ApprovedApplyFailure::Applied(report)) => {
                            (report, Some(format!("{error:#}")))
                        }
                        Some(ward::ApprovedApplyFailure::NoWrite)
                            if is_final_authority_drift(&error) =>
                        {
                            claim.preserve();
                            audit_reservation.preserve()?;
                            return json_response(
                                409,
                                &json!({
                                    "blocked": true,
                                    "why": "proposal-recovery-evidence-diverged",
                                    "proposalId": proposal_id,
                                    "terminal": false,
                                }),
                            );
                        }
                        Some(
                            failure @ (ward::ApprovedApplyFailure::RolledBack
                            | ward::ApprovedApplyFailure::RolledBackCleanupFailed {
                                ..
                            }),
                        ) if is_final_authority_drift(&error) => {
                            if let Some(opened) = opened_window.as_ref() {
                                claim.preserve();
                                append_open_window_revalidation_failure(
                                    &conn,
                                    pending,
                                    opened,
                                    &decision_semantics.approval_path_label,
                                    decision_approver,
                                    note.as_deref(),
                                    decision_now,
                                )?;
                                audit_reservation.finish()?;
                                claim.consume()?;
                                return final_authority_drift_response(proposal_id, true, &failure);
                            }
                            claim.restore_pending(&document)?;
                            audit_reservation.finish()?;
                            return final_authority_drift_response(proposal_id, false, &failure);
                        }
                        Some(
                            failure @ (ward::ApprovedApplyFailure::RolledBack
                            | ward::ApprovedApplyFailure::RolledBackCleanupFailed {
                                ..
                            }),
                        ) => {
                            claim.restore_pending(&document)?;
                            audit_reservation.finish()?;
                            return approved_apply_failed_response(
                                proposal_id,
                                &error,
                                &failure,
                                true,
                            );
                        }
                        Some(failure @ ward::ApprovedApplyFailure::NoWrite)
                        | Some(failure @ ward::ApprovedApplyFailure::Ambiguous { .. }) => {
                            claim.preserve();
                            audit_reservation.preserve()?;
                            return approved_apply_failed_response(
                                proposal_id,
                                &error,
                                &failure,
                                true,
                            );
                        }
                        None => return Err(error),
                    }
                }
            }
        };
        if report.is_refused() {
            let rollback_edits = proposal_rollback_edits(&applying)?;
            let expected_after = proposal_expected_after(&edits);
            let rollback = apply_after_review_approval(
                &ward,
                review_kind,
                &rollback_edits,
                &authorization,
                ApprovedApplyContext {
                    scheduled,
                    expected_before: &expected_after,
                    expected_resolved: &expected_resolved,
                },
                ward::ApprovedApplyMode::Recovery,
                None,
            )?;
            if rollback.is_refused() {
                anyhow::bail!(
                    "Ward refused both recovery and restoration for proposal {proposal_id}"
                );
            }
            append_proposal_refusal_audit(
                &conn,
                proposal_id,
                &familiar_id,
                &applying.weave_hash,
                decision_approver,
                &targets,
                pending.channel,
                decision_now,
            )?;
            audit_reservation.finish()?;
            claim.restore_pending(&document)?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-revalidation-failed",
                    "proposalId": proposal_id,
                }),
            );
        }
        let approved_bytes = approved_bytes_by_resolved(&report, &edits)?;
        if let Err(error) = audit_reservation.verify_store_path(&proposal_store_path) {
            audit_reservation.preserve()?;
            return proposal_audit_persist_failed_response(proposal_id, &report, &error);
        }
        if let Err(error) = finalize_approved_proposal(
            &conn,
            ApprovedProposalFinalization {
                proposal_id,
                familiar_id: &familiar_id,
                workspace: &workspace,
                weave_hash: &applying.weave_hash,
                approver: decision_approver,
                apply_report: &report,
                gated_targets: &gated_targets,
                approved_bytes: &approved_bytes,
                files_touched: &targets,
                rationale: applying.rationale.as_deref(),
                approval_path_label: &decision_semantics.approval_path_label,
                window_close: decision_semantics.window_close.as_ref(),
                channel: pending.channel,
                probe_summary: applying.probe_summary.as_ref(),
                decided_at: decision_now,
            },
        ) {
            audit_reservation.preserve()?;
            return proposal_audit_persist_failed_response(proposal_id, &report, &error);
        }
        audit_reservation.finish()?;
        maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
        claim.consume()?;
        let mut response = json!({
            "ok": true,
            "decision": "approved",
            "proposalId": proposal_id,
            "filesTouched": targets,
            "recovered": true,
        });
        if let Some(summary) = applying.probe_summary {
            let object = response
                .as_object_mut()
                .expect("proposal recovery response is an object");
            object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
            object.insert("probeSummary".to_string(), json!(summary));
        }
        if let Some(error) = apply_cleanup_error {
            return approved_apply_cleanup_failed_response(proposal_id, &report, &error);
        }
        return json_response(200, &response);
    }

    if review_kind == PendingReviewKind::Authority {
        for target in &gated_targets {
            let request = coven_threads_core::MutationRequest {
                surface: coven_threads_core::SurfaceId::new(target.clone()),
                writer: pending.writer.clone(),
                channel: pending.channel,
                identity_context: identity_context.clone(),
            };
            let verdict = coven_threads_core::validate_fail_closed(&state.weave, &request);
            crate::threads_gate::append_audit_row(
                &conn,
                &familiar_id,
                &state.familiar_uuid,
                state.weave.weave_hash(),
                &request,
                &verdict,
                decision_now,
            )?;
            if !verdict.permits_write() {
                if let Some(opened) = opened_window.as_ref() {
                    claim.preserve();
                    append_open_window_revalidation_failure(
                        &conn,
                        pending,
                        opened,
                        &decision_semantics.approval_path_label,
                        decision_approver,
                        note.as_deref(),
                        decision_now,
                    )?;
                    audit_reservation.finish()?;
                    claim.consume()?;
                    return json_response(
                        409,
                        &json!({
                            "blocked": true,
                            "why": "proposal-revalidation-failed",
                            "proposalId": proposal_id,
                            "terminal": true,
                            "verdict": verdict,
                        }),
                    );
                }
                append_proposal_refusal_audit(
                    &conn,
                    proposal_id,
                    &familiar_id,
                    state.weave.weave_hash(),
                    decision_approver,
                    &targets,
                    pending.channel,
                    decision_now,
                )?;
                audit_reservation.finish()?;
                return json_response(
                    409,
                    &json!({
                        "blocked": true,
                        "why": "proposal-revalidation-failed",
                        "proposalId": proposal_id,
                        "verdict": verdict,
                    }),
                );
            }
        }
    }

    let coherence_reports = if review_kind == PendingReviewKind::Coherence {
        Some(
            coherence_evidence
                .as_ref()
                .and_then(|evidence| evidence.reports.as_deref())
                .context("valid coherence evidence has no current reports")?,
        )
    } else {
        None
    };
    let mut approval_budget = match ward::validate_file_edit_budget(&edits) {
        Ok(budget) => budget,
        Err(error) => {
            let limit = ward::ward_edit_budget_failure(&error)
                .expect("file-edit budget validation returns a typed failure");
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return ward_apply_too_large_response(limit);
        }
    };
    let before_images = match proposal_before_images(
        &workspace,
        &adjudication.decisions,
        scheduled,
        review_kind,
        coherence_reports,
        &mut approval_budget,
    ) {
        Ok(before_images) => before_images,
        Err(error) => {
            if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                claim.restore_pending(&document)?;
                audit_reservation.finish()?;
                return ward_apply_too_large_response(limit);
            }
            return Err(error);
        }
    };
    if let Some(reports) = coherence_reports {
        if verify_coherence_before_images_match_reports(&before_images, reports).is_err() {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            let summary = crate::ward_probes::ProbeSummary::unscored_targets(targets.len());
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-probes-stale",
                    "proposalId": proposal_id,
                    "reviewKind": review_kind.as_str(),
                    "probeSummary": summary,
                    "probeEvidenceDegraded": { "reason": "proposal-probes-stale" },
                }),
            );
        }
    }
    maybe_mutate_proposal_baseline_before_commitment(&conn, proposal_id)?;
    let recovery_commitment = proposal_recovery_commitment(
        &config,
        &document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization,
            baseline_snapshot: &state.baseline_snapshot,
            identity_context: identity_context.as_ref(),
            require_bound_identity_context: true,
            version: ProposalRecoveryVersion::V3,
        },
    )?;
    let applying = ProposalApplyingState {
        decision: "approve".to_string(),
        recovery_commitment,
        baseline_snapshot: Some(state.baseline_snapshot.clone()),
        weave_hash: state.weave.weave_hash().to_vec(),
        before_images,
        rationale: note.clone(),
        probe_summary: probe_summary.clone(),
    };
    let expected_resolved =
        proposal_expected_resolved_surfaces(&applying, &adjudication.decisions)?;
    append_proposal_apply_intent(
        &conn,
        proposal_id,
        &familiar_id,
        decision_approver,
        &targets,
        &applying,
        pending.channel,
        decision_now,
    )?;
    audit_reservation.preserve_if_unfinished();
    if let Err(error) =
        persist_proposal_applying_state(&claim.path, &document, durable_request.as_ref(), &applying)
    {
        if let Some(limit) = crate::proposal_store::quota_failure(&error) {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return proposal_quota_exceeded_response(limit);
        }
        return Err(error);
    }
    claim.preserve();
    maybe_fail_proposal_decision(
        ProposalDecisionFailpoint::ApplyIntentBeforeWrite,
        proposal_id,
    )?;
    match ward_config_is_unchanged(&workspace, &config) {
        Ok(true) => {}
        Ok(false) => {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-recovery-evidence-diverged",
                    "proposalId": proposal_id,
                }),
            );
        }
        Err(error) => {
            claim.restore_pending(&document)?;
            audit_reservation.finish()?;
            return Err(error);
        }
    }
    if let Err(error) = pause_threads_final_commit_fixture(coven_home) {
        claim.restore_pending(&document)?;
        audit_reservation.finish()?;
        return Err(error);
    }
    let expected_before = proposal_expected_before(&applying)?;
    let (report, apply_cleanup_error) = {
        let mut final_authority_check = || {
            ensure_proposal_final_authority_unchanged(
                &conn,
                &config,
                &document,
                ProposalRecoveryContext {
                    coven_home,
                    workspace: &workspace,
                    familiar_id: &familiar_id,
                    authorization: &authorization,
                    baseline_snapshot: applying
                        .baseline_snapshot
                        .as_ref()
                        .expect("new applying state carries its validated baseline snapshot"),
                    identity_context: None,
                    require_bound_identity_context: false,
                    version: ProposalRecoveryVersion::V3,
                },
                &applying.recovery_commitment,
            )
        };
        match apply_after_review_approval(
            &ward,
            review_kind,
            &edits,
            &authorization,
            ApprovedApplyContext {
                scheduled,
                expected_before: &expected_before,
                expected_resolved: &expected_resolved,
            },
            ward::ApprovedApplyMode::Initial,
            Some(&mut final_authority_check),
        ) {
            Ok(report) => (report, None),
            Err(error) => {
                if let Some(limit) = ward::ward_edit_budget_failure(&error) {
                    claim.restore_pending(&document)?;
                    audit_reservation.finish()?;
                    return ward_apply_too_large_response(limit);
                }
                match ward::approved_apply_failure(&error).cloned() {
                    Some(ward::ApprovedApplyFailure::Applied(report)) => {
                        (report, Some(format!("{error:#}")))
                    }
                    Some(
                        failure @ (ward::ApprovedApplyFailure::NoWrite
                        | ward::ApprovedApplyFailure::RolledBack
                        | ward::ApprovedApplyFailure::RolledBackCleanupFailed { .. }),
                    ) if is_final_authority_drift(&error) => {
                        if let Some(opened) = opened_window.as_ref() {
                            claim.preserve();
                            append_open_window_revalidation_failure(
                                &conn,
                                pending,
                                opened,
                                &decision_semantics.approval_path_label,
                                decision_approver,
                                note.as_deref(),
                                decision_now,
                            )?;
                            audit_reservation.finish()?;
                            claim.consume()?;
                            return final_authority_drift_response(proposal_id, true, &failure);
                        }
                        append_proposal_refusal_audit(
                            &conn,
                            proposal_id,
                            &familiar_id,
                            state.weave.weave_hash(),
                            decision_approver,
                            &targets,
                            pending.channel,
                            decision_now,
                        )?;
                        claim.restore_pending(&document)?;
                        audit_reservation.finish()?;
                        return final_authority_drift_response(proposal_id, false, &failure);
                    }
                    Some(
                        failure @ (ward::ApprovedApplyFailure::NoWrite
                        | ward::ApprovedApplyFailure::RolledBack
                        | ward::ApprovedApplyFailure::RolledBackCleanupFailed { .. }),
                    ) => {
                        claim.restore_pending(&document)?;
                        audit_reservation.finish()?;
                        return approved_apply_failed_response(
                            proposal_id,
                            &error,
                            &failure,
                            false,
                        );
                    }
                    Some(failure @ ward::ApprovedApplyFailure::Ambiguous { .. }) => {
                        claim.preserve();
                        audit_reservation.preserve()?;
                        return approved_apply_failed_response(
                            proposal_id,
                            &error,
                            &failure,
                            false,
                        );
                    }
                    None => return Err(error),
                }
            }
        }
    };
    if report.is_refused() {
        append_proposal_refusal_audit(
            &conn,
            proposal_id,
            &familiar_id,
            state.weave.weave_hash(),
            decision_approver,
            &targets,
            pending.channel,
            decision_now,
        )?;
        audit_reservation.finish()?;
        claim.restore_pending(&document)?;
        return json_response(
            409,
            &json!({ "blocked": true, "why": "proposal-revalidation-failed" }),
        );
    }
    let approved_bytes = approved_bytes_by_resolved(&report, &edits)?;
    maybe_fail_proposal_decision(ProposalDecisionFailpoint::ApplyBeforeAudit, proposal_id)?;
    if let Err(error) = audit_reservation.verify_store_path(&proposal_store_path) {
        audit_reservation.preserve()?;
        return proposal_audit_persist_failed_response(proposal_id, &report, &error);
    }
    if let Err(error) = finalize_approved_proposal(
        &conn,
        ApprovedProposalFinalization {
            proposal_id,
            familiar_id: &familiar_id,
            workspace: &workspace,
            weave_hash: state.weave.weave_hash(),
            approver: decision_approver,
            apply_report: &report,
            gated_targets: &gated_targets,
            approved_bytes: &approved_bytes,
            files_touched: &targets,
            rationale: note.as_deref(),
            approval_path_label: &decision_semantics.approval_path_label,
            window_close: decision_semantics.window_close.as_ref(),
            channel: pending.channel,
            probe_summary: probe_summary.as_ref(),
            decided_at: decision_now,
        },
    ) {
        audit_reservation.preserve()?;
        return proposal_audit_persist_failed_response(proposal_id, &report, &error);
    }
    audit_reservation.finish()?;
    maybe_fail_proposal_decision(ProposalDecisionFailpoint::AuditBeforeCleanup, proposal_id)?;
    claim.consume()?;
    let mut response = json!({
        "ok": true,
        "decision": "approved",
        "proposalId": proposal_id,
        "filesTouched": targets,
        "note": note,
    });
    if let Some(summary) = probe_summary {
        let object = response
            .as_object_mut()
            .expect("proposal decision response is an object");
        object.insert("reviewKind".to_string(), json!(review_kind.as_str()));
        object.insert("probeSummary".to_string(), json!(summary));
    }
    if let Some(error) = apply_cleanup_error {
        return approved_apply_cleanup_failed_response(proposal_id, &report, &error);
    }
    json_response(200, &response)
}

fn find_pending_proposal(coven_home: &Path, proposal_id: Uuid) -> Result<Option<PathBuf>> {
    let pending_dir = coven_home.join("pending");
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };
    let needle = proposal_id.to_string();
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.contains(&needle) {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

fn read_pending_proposal_file(path: &Path) -> Result<Vec<u8>> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading pending proposal metadata {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file(),
        "pending proposal is not a regular file"
    );
    let observed_bytes = metadata.len();
    if observed_bytes > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES {
        return Err(crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes: observed_bytes,
            incoming_bytes: 0,
            attempted_bytes: observed_bytes,
            max_bytes: crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    let raw = read_and_preflight_proposal_file(path)?;
    let observed_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX);
    if observed_bytes > crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES {
        return Err(crate::proposal_store::ProposalQuotaExceeded::Bytes {
            current_bytes: observed_bytes,
            incoming_bytes: 0,
            attempted_bytes: observed_bytes,
            max_bytes: crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES,
        }
        .into());
    }
    Ok(raw)
}

fn quarantine_scheduler_candidate(coven_home: &Path, path: &Path, error: &anyhow::Error) {
    let quarantine = crate::proposal_store::quarantine(coven_home, path, "invalid");
    let outcome = match quarantine {
        Ok(Some(destination)) => format!(" quarantined at {}", destination.display()),
        Ok(None) => " disappeared before quarantine".to_string(),
        Err(quarantine_error) => format!(" quarantine failed: {quarantine_error:#}"),
    };
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!(
            "threads scheduler: invalid proposal {}: {error:#};{outcome}",
            path.display()
        ),
    );
}

fn quarantine_proposal_recovery_claim(
    coven_home: &Path,
    claim: &mut PendingDecisionClaim,
    audit_reservation: store::WardAuditReservation<'_>,
    proposal_id: &str,
    quarantine_reason: &str,
    why: &str,
    summary: &str,
) -> Result<ApiResponse> {
    claim.preserve();
    audit_reservation.release_if_unneeded()?;
    let quarantine = crate::proposal_store::quarantine(coven_home, &claim.path, quarantine_reason)?
        .context("proposal recovery claim disappeared before quarantine")?;
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!(
            "threads proposal {proposal_id}: {summary}; quarantined at {} for manual recovery",
            quarantine.display()
        ),
    );
    json_response(
        409,
        &json!({
            "blocked": true,
            "why": why,
            "proposalId": proposal_id,
            "terminal": false,
            "manualRecoveryRequired": true,
            "quarantined": true,
            "quarantinePath": quarantine.display().to_string(),
        }),
    )
}

fn read_pending_proposal_document(path: &Path) -> Result<ProposalEnvelopeDocument> {
    let raw = read_pending_proposal_file(path)
        .with_context(|| format!("reading scheduled proposal {}", path.display()))?;
    let document = ProposalEnvelopeDocument::parse_preflighted(&raw)
        .with_context(|| format!("parsing scheduled proposal {}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("proposal filename is not UTF-8")?;
    let pending_name = name
        .strip_suffix(".approve.deciding")
        .or_else(|| name.strip_suffix(".reject.deciding"))
        .unwrap_or(name);
    anyhow::ensure!(
        pending_name.ends_with(&format!("{}.json", document.pending().id.0)),
        "proposal filename does not match its internal id"
    );
    Ok(document)
}

fn parse_scheduler_authority_document(
    path: &Path,
    mut document: ProposalEnvelopeDocument,
) -> Result<(
    Uuid,
    time::OffsetDateTime,
    Option<crate::proposal_scheduler::ScheduledProposal>,
    Option<ProposalDecisionRequest>,
)> {
    let request = document.decision_request.take();
    match document.authority {
        ProposalAuthority::Scheduled(proposal) => Ok((
            proposal.pending().id.0,
            proposal.pending().staged_at,
            Some(*proposal),
            request,
        )),
        ProposalAuthority::Legacy(proposal) => {
            let _ = path;
            Ok((proposal.id.0, proposal.staged_at, None, request))
        }
    }
}

fn pending_document_protected_targets(
    coven_home: &Path,
    document: &ProposalEnvelopeDocument,
) -> Result<Vec<String>> {
    let pending = document.pending();
    let familiar_id = human_familiar_id_for_weave(coven_home, pending.familiar_id)?
        .context("proposal familiar is unavailable for protected-target classification")?;
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config = ward::WardConfig::load(&workspace)?
        .context("proposal Ward is unavailable for protected-target classification")?;
    let edits = staged_edits_to_ward_edits(pending)?;
    let ward = ward::Ward::new(&workspace, config)?;
    let adjudication = ward.evaluate(&ward::Proposal {
        targets: edits.into_iter().map(|edit| edit.target).collect(),
        authorization: authorization_from_writer(&pending.writer),
    });
    protected_proposal_targets(&adjudication, &ward)
}

/// Process one deterministic round-robin batch. The persistent filename cursor
/// prevents a prefix of human-only proposals from starving later due work.
pub(crate) fn process_due_threads_proposals(coven_home: &Path) -> Result<usize> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    checkpoint(Phase::SchedulerPassLockWait);
    #[cfg(feature = "threads-test-clock")]
    if crate::threads_clock::fixture_mode_enabled(coven_home)? {
        crate::daemon::append_daemon_recovery_log(
            coven_home,
            "threads_scheduler_checkpoint phase=pass-lock-wait",
        );
    }
    let _pass_guard = threads_scheduler_pass_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("threads proposal scheduler lock is poisoned"))?;
    checkpoint(Phase::SchedulerPassLockAcquired);
    let (deferred, mut completed) = {
        checkpoint(Phase::SchedulerAuditLockWait);
        let _audit_guard = ward_write_audit_lock()
            .lock()
            .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?;
        checkpoint(Phase::SchedulerAuditLockAcquired);
        let deferred = reconcile_scheduled_submission_reservations(coven_home)?;
        let conn = store::open_store(&store_path(coven_home))?;
        window_recovery::restore_for_review(coven_home, &conn, None)?;
        (
            deferred,
            window_recovery::settle_due_orphans(coven_home, &conn)?
                + window_recovery::settle_due_quarantined(coven_home, &conn),
        )
    };
    checkpoint(Phase::SchedulerReconcileReady);
    let candidates = scheduler_candidate_batch(coven_home)?;
    checkpoint(Phase::SchedulerCandidatesReady);
    let last_cursor = candidates.last().map(|(name, _)| name.clone());
    let now = crate::threads_clock::now(coven_home)?;
    for (name, path) in candidates {
        if deferred.paths.contains(&path) {
            continue;
        }
        if name.ends_with(".deciding") {
            let document = match read_pending_proposal_document(&path) {
                Ok(document) => document,
                Err(error) => {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
            };
            if deferred.proposal_ids.contains(&document.pending().id.0) {
                continue;
            }
            match recover_proposal_claim_document(coven_home, &path, document) {
                Ok(true) => completed += 1,
                Ok(false) => {}
                Err(error) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: claim recovery failed for {}: {error:#}",
                        path.display()
                    ),
                ),
            }
            continue;
        }

        checkpoint(Phase::SchedulerAuditLockWait);
        let mut proposal_guard = Some(
            ward_write_audit_lock()
                .lock()
                .map_err(|_| anyhow::anyhow!("Ward write/audit lock is poisoned"))?,
        );
        checkpoint(Phase::SchedulerAuditLockAcquired);
        let document = match read_pending_proposal_document(&path) {
            Ok(document) => document,
            Err(error) => {
                quarantine_scheduler_candidate(coven_home, &path, &error);
                continue;
            }
        };
        if deferred.proposal_ids.contains(&document.pending().id.0) {
            continue;
        }
        checkpoint(Phase::SchedulerDocumentReady);
        let conn = store::open_store(&store_path(coven_home))?;
        checkpoint(Phase::SchedulerStoreReady);
        if window_recovery::visibility_interrupted(&conn, &document.pending().id.to_string())?
            && window_recovery::deadline_replay_matches(coven_home, &conn, &document, now)?
                != Some(false)
        {
            continue;
        }
        let mut rejection_only = false;
        if document.scheduled().is_some()
            || PendingReviewKind::from_stored_value(document.review_kind.as_deref()).is_some()
        {
            match validate_proposal_submission_document(coven_home, &conn, &document) {
                Ok(ScheduledSubmissionValidation::Verified) => {}
                Ok(ScheduledSubmissionValidation::Reject(_)) => {
                    rejection_only = true;
                }
                Err(error)
                    if error
                        .downcast_ref::<HistoricalDecisionReviewRequired>()
                        .is_some()
                        && proposal_retention_expired(coven_home, &conn, &document, now)? =>
                {
                    // This admits only proven-unapplied expiry, not approval.
                    // Its server-owned claim must still validate the full receipt.
                }
                Err(error) if invalid_scheduled_submission_authority(&error) => {
                    drop(conn);
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
                Err(error) => {
                    drop(conn);
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: submission receipt unavailable for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                    continue;
                }
            }
        }
        checkpoint(Phase::SchedulerValidationReady);
        let mut opened_window =
            proposal_window_opened(&conn, &document.pending().id.0.to_string())?;
        let retention_expired =
            !rejection_only && proposal_retention_expired(coven_home, &conn, &document, now)?;
        checkpoint(Phase::SchedulerStoreCloseBegin);
        drop(conn);
        checkpoint(Phase::SchedulerStoreCloseReady);
        if document
            .scheduled()
            .is_some_and(|proposal| proposal.veto_deadline().is_some())
            && !opened_window
        {
            if let Err(error) = ensure_proposal_window_opened_audit(
                coven_home,
                document
                    .scheduled()
                    .expect("guard established scheduled proposal"),
                document.identity_evidence,
                document.auto_regression_evidence,
                now,
            ) {
                if invalid_scheduled_submission_authority(&error) {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                } else {
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: proposal window audit failed for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                }
                continue;
            }
            opened_window = true;
        }
        let mut revalidation_required = rejection_only
            || (opened_window
                && document
                    .scheduled()
                    .is_none_or(|proposal| proposal.veto_deadline().is_none()));
        if revalidation_required {
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: proposal {} requires non-authorizing recovery \
                     through the terminal decision boundary",
                    path.display()
                ),
            );
        }
        let protected_targets = match pending_document_protected_targets(coven_home, &document) {
            Ok(targets) => targets,
            Err(error) if opened_window => {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: live classification failed for opened proposal {}: \
                         {error:#}; recovering through the terminal decision boundary",
                        path.display()
                    ),
                );
                revalidation_required = true;
                Vec::new()
            }
            Err(error) => {
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: protected-target classification failed for {}: \
                         {error:#}; retained for retry",
                        path.display()
                    ),
                );
                continue;
            }
        };
        if !protected_targets.is_empty() || revalidation_required {
            if let Some(proposal) = document.scheduled().filter(|_| !rejection_only) {
                if let Err(error) = ensure_proposal_window_opened_audit(
                    coven_home,
                    proposal,
                    document.identity_evidence,
                    document.auto_regression_evidence,
                    now,
                ) {
                    crate::daemon::append_daemon_recovery_log(
                        coven_home,
                        &format!(
                            "threads scheduler: protected proposal window audit failed for {}: \
                             {error:#}; retained for retry",
                            path.display()
                        ),
                    );
                    continue;
                }
            }
            let proposal_id = document.pending().id.0.to_string();
            // Resume the durable verb so claim recovery reaches live reclassification
            // instead of conflicting with an interrupted approval request.
            let request = document.decision_request.as_ref();
            let decision = request.map_or("reject", |request| request.decision.as_str());
            let body = request
                .and_then(|request| request.rationale.as_ref())
                .map(|note| json!({ "note": note }).to_string());
            drop(proposal_guard.take());
            match decide_threads_proposal_automatic(
                coven_home,
                &proposal_id,
                decision,
                body.as_deref(),
            ) {
                Ok(response) if scheduler_response_completed(&response, &path) => completed += 1,
                Ok(response) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: proposal refusal failed for {}: \
                         HTTP {} {}; retained for retry",
                        path.display(),
                        response.status,
                        response.body
                    ),
                ),
                Err(error) => crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: proposal refusal failed for {}: \
                         {error:#}; retained for retry",
                        path.display()
                    ),
                ),
            }
            continue;
        }
        let scheduled_identity_evidence = document.identity_evidence;
        let scheduled_auto_regression_evidence = document.auto_regression_evidence;
        let (proposal_id, _staged_at, proposal, request) =
            match parse_scheduler_authority_document(&path, document) {
                Ok(parsed) => parsed,
                Err(error) => {
                    quarantine_scheduler_candidate(coven_home, &path, &error);
                    continue;
                }
            };
        let result = (|| -> Result<bool> {
            if let Some(request) = request {
                let body = request
                    .rationale
                    .map(|note| json!({ "note": note }).to_string());
                drop(proposal_guard.take());
                let response = decide_threads_proposal_automatic(
                    coven_home,
                    &proposal_id.to_string(),
                    &request.decision,
                    body.as_deref(),
                )?;
                return Ok(scheduler_response_completed(&response, &path));
            }
            if retention_expired {
                drop(proposal_guard.take());
                let response = expire_threads_proposal(coven_home, &proposal_id.to_string())?;
                if scheduler_response_completed(&response, &path) {
                    return Ok(true);
                }
                let reason = anyhow::anyhow!(
                    "expired proposal could not be terminally rejected: HTTP {} {}",
                    response.status,
                    response.body
                );
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: expiry failure for {}: {reason:#}; retained for retry",
                        path.display()
                    ),
                );
                return Ok(false);
            }
            let Some(proposal) = proposal else {
                return Ok(false);
            };
            ensure_proposal_window_opened_audit(
                coven_home,
                &proposal,
                scheduled_identity_evidence,
                scheduled_auto_regression_evidence,
                now,
            )?;
            let due = match &proposal.classification().approval_path {
                coven_threads_core::ApprovalPath::AutoRegression { veto: None } => true,
                coven_threads_core::ApprovalPath::AutoRegression { veto: Some(_) }
                | coven_threads_core::ApprovalPath::FamiliarCoherence { .. } => proposal
                    .veto_deadline()
                    .is_some_and(|deadline| now >= deadline),
                coven_threads_core::ApprovalPath::HumanApproval
                | coven_threads_core::ApprovalPath::HumanApprovalWithRationale => false,
            };
            if !due {
                return Ok(false);
            }
            drop(proposal_guard.take());
            let response = decide_threads_proposal_automatic(
                coven_home,
                &proposal_id.to_string(),
                "approve",
                None,
            )?;
            if scheduler_response_completed(&response, &path) {
                return Ok(true);
            }
            let reason = serde_json::from_str::<Value>(&response.body)
                .ok()
                .and_then(|body| body.get("why").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string());
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: due proposal {} did not terminalize: HTTP {} {reason}; \
                     retained for retry",
                    path.display(),
                    response.status
                ),
            );
            Ok(false)
        })();
        match result {
            Ok(true) => completed += 1,
            Ok(false) => {}
            Err(error) => crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads scheduler: scheduled proposal failed for {}: {error:#}",
                    path.display()
                ),
            ),
        }
    }
    if let Some(cursor) = last_cursor {
        checkpoint(Phase::SchedulerCursorBegin);
        write_scheduler_cursor(coven_home, &cursor)?;
        checkpoint(Phase::SchedulerCursorReady);
    }
    checkpoint(Phase::SchedulerPassReady);
    Ok(completed)
}

#[derive(Debug, Default)]
struct DeferredScheduledSubmissions {
    proposal_ids: BTreeSet<Uuid>,
    paths: BTreeSet<PathBuf>,
}

fn defer_scheduled_submission(
    deferred: &mut DeferredScheduledSubmissions,
    coven_home: &Path,
    proposal_id: Uuid,
    path: &Path,
    only_proposal: Option<Uuid>,
    error: anyhow::Error,
) -> Result<()> {
    if only_proposal.is_some() {
        return Err(error);
    }
    crate::daemon::append_daemon_recovery_log(
        coven_home,
        &format!("threads scheduler: {error:#}; retained for retry"),
    );
    deferred.proposal_ids.insert(proposal_id);
    deferred.paths.insert(path.to_path_buf());
    Ok(())
}

fn recoverable_submission_append_failure(error: &anyhow::Error) -> bool {
    match error
        .chain()
        .find_map(|cause| cause.downcast_ref::<rusqlite::Error>())
    {
        Some(rusqlite::Error::SqliteFailure(code, message)) => {
            code.code == rusqlite::ErrorCode::ConstraintViolation
                && code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
                && message.as_deref() == Some("Ward audit reservation is exhausted")
        }
        Some(_) => false,
        // This append helper's non-SQL errors are receipt validation/serialization.
        None => true,
    }
}

fn reconcile_scheduled_submission_reservations(
    coven_home: &Path,
) -> Result<DeferredScheduledSubmissions> {
    let store_path = store_path(coven_home);
    let conn = store::open_store(&store_path)?;
    reconcile_scheduled_submission_reservations_with_conn(coven_home, &store_path, &conn, None)
}

fn reconcile_scheduled_submission_reservations_with_conn(
    coven_home: &Path,
    store_path: &Path,
    conn: &rusqlite::Connection,
    only_proposal: Option<Uuid>,
) -> Result<DeferredScheduledSubmissions> {
    let prefix = format!(
        "{}%",
        crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
    );
    let reservations = {
        let mut statement = conn.prepare(
            "SELECT token, purpose, reserved_bytes
             FROM coven_ward_audit_reservations
             WHERE purpose LIKE ?1",
        )?;
        let rows = statement
            .query_map([prefix], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    let mut deferred = DeferredScheduledSubmissions::default();
    for (token, purpose, reserved_bytes) in reservations {
        let recovery = match crate::threads_gate::parse_scheduled_submission_recovery(&purpose) {
            Ok(Some(recovery)) => recovery,
            Ok(None) => continue,
            Err(error) => {
                conn.execute(
                    "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                    [&token],
                )
                .context("releasing malformed scheduled submission reservation")?;
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: discarded malformed scheduled submission \
                         reservation {token}: {error:#}"
                    ),
                );
                continue;
            }
        };
        let proposal_id = match Uuid::parse_str(recovery.proposal_id()) {
            Ok(proposal_id) => proposal_id,
            Err(error) => {
                conn.execute(
                    "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                    [&token],
                )
                .context("releasing invalid scheduled submission reservation")?;
                crate::daemon::append_daemon_recovery_log(
                    coven_home,
                    &format!(
                        "threads scheduler: discarded scheduled submission reservation \
                         {token} with invalid proposal id: {error}"
                    ),
                );
                continue;
            }
        };
        if only_proposal.is_some_and(|expected| expected != proposal_id) {
            continue;
        }
        let Some(path) = find_pending_proposal(coven_home, proposal_id)? else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing orphaned scheduled submission reservation")?;
            continue;
        };
        let raw = match read_pending_proposal_file(&path) {
            Ok(raw) => raw,
            Err(error) => {
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery read failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
        };
        if !recovery.matches_body(&raw) {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing divergent scheduled submission reservation")?;
            continue;
        }
        let document = match ProposalEnvelopeDocument::parse_preflighted(&raw) {
            Ok(document) => document,
            Err(error) => {
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery parse failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
        };
        let Some(scheduled) = document.scheduled() else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing non-scheduled submission reservation")?;
            continue;
        };
        if scheduled.pending().id.0 != proposal_id {
            defer_scheduled_submission(
                &mut deferred,
                coven_home,
                proposal_id,
                &path,
                only_proposal,
                anyhow::anyhow!(
                    "submission recovery id diverged for {} (reservation {token})",
                    path.display()
                ),
            )?;
            continue;
        }
        let receipt_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
            [proposal_id.to_string()],
            |row| row.get(0),
        )?;
        if receipt_count == 0 {
            let required_bytes = match u64::try_from(reserved_bytes) {
                Ok(bytes) if bytes > 0 => bytes,
                _ => {
                    defer_scheduled_submission(
                        &mut deferred, coven_home, proposal_id, &path, only_proposal,
                        anyhow::anyhow!("submission recovery reservation {token} has invalid capacity {reserved_bytes} for {}", path.display()),
                    )?;
                    continue;
                }
            };
            let reservation = match store::WardAuditReservation::acquire(
                conn,
                store_path,
                &token,
                &purpose,
                required_bytes,
            ) {
                Ok(reservation) => reservation,
                Err(error) if store::ward_audit_capacity_failure(&error).is_some() => {
                    defer_scheduled_submission(
                        &mut deferred, coven_home, proposal_id, &path, only_proposal,
                        error.context(format!("submission recovery capacity admission failed for {} (reservation {token})", path.display())),
                    )?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Err(error) = crate::threads_gate::append_scheduled_submission_audit(
                reservation.connection(),
                scheduled,
                document.identity_evidence,
                document.auto_regression_evidence,
                recovery.familiar_id(),
                recovery.weave_hash(),
                recovery.window_replay_body(&raw),
            ) {
                reservation.release_if_unneeded()?;
                if !recoverable_submission_append_failure(&error) {
                    return Err(error);
                }
                defer_scheduled_submission(
                    &mut deferred,
                    coven_home,
                    proposal_id,
                    &path,
                    only_proposal,
                    error.context(format!(
                        "submission recovery append failed for {} (reservation {token})",
                        path.display()
                    )),
                )?;
                continue;
            }
            reservation.finish()?;
        } else {
            conn.execute(
                "DELETE FROM coven_ward_audit_reservations WHERE token = ?1",
                [&token],
            )
            .context("releasing completed scheduled submission reservation")?;
        }
    }
    Ok(deferred)
}

#[cfg(test)]
fn recover_proposal_claim(coven_home: &Path, claim_path: &Path) -> Result<bool> {
    let document = read_pending_proposal_document(claim_path)
        .with_context(|| format!("reading proposal claim {}", claim_path.display()))?;
    recover_proposal_claim_document(coven_home, claim_path, document)
}

fn recover_proposal_claim_document(
    coven_home: &Path,
    claim_path: &Path,
    document: ProposalEnvelopeDocument,
) -> Result<bool> {
    let name = claim_path
        .file_name()
        .and_then(|name| name.to_str())
        .context("proposal claim filename is not UTF-8")?;
    let (_, suffix) = name
        .rsplit_once(".json.")
        .context("proposal claim filename lacks decision suffix")?;
    let decision = suffix
        .strip_suffix(".deciding")
        .filter(|decision| matches!(*decision, "approve" | "reject"))
        .context("proposal claim has unknown decision")?;
    let proposal_id = document.pending().id.0;
    let applying = document.decision_state;
    let request = document.decision_request;
    let body = request
        .and_then(|request| request.rationale)
        .or_else(|| applying.and_then(|state| state.rationale))
        .map(|note| json!({ "note": note }).to_string());
    let response = decide_threads_proposal_automatic(
        coven_home,
        &proposal_id.to_string(),
        decision,
        body.as_deref(),
    )?;
    Ok(scheduler_response_completed(&response, claim_path))
}

fn ensure_proposal_window_opened_audit(
    coven_home: &Path,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let conn = store::open_store(&store_path(coven_home))?;
    ensure_proposal_window_opened_audit_with_conn(
        coven_home,
        &conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
        now,
    )
}

fn committed_opening_detail(
    classification: &coven_threads_core::ProposalClassification,
    deadline: time::OffsetDateTime,
    earliest_close: time::OffsetDateTime,
) -> coven_threads_core::ProposalWindowAuditDetail {
    coven_threads_core::ProposalWindowAuditDetail {
        approval_path_label: classification.approval_path.display_label().to_string(),
        deadline,
        earliest_close,
        evidence_replay_hash_hex: classification
            .evidence_replay_hash
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
        affected_regions: classification
            .affected_regions
            .iter()
            .map(|region| region.as_str().to_string())
            .collect(),
    }
}

fn ensure_proposal_window_opened_audit_with_conn(
    _coven_home: &Path,
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let (Some(deadline), Some(earliest_close)) =
        (proposal.veto_deadline(), proposal.earliest_close())
    else {
        return Ok(());
    };
    let pending = proposal.pending();
    if proposal_window_opened(conn, &pending.id.0.to_string())? {
        return Ok(());
    }
    let (familiar_id, weave_hash) = scheduled_submission_authority(
        conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
    )?;
    let targets: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let detail = committed_opening_detail(proposal.classification(), deadline, earliest_close);
    let detail = serde_json::to_string(&detail)?;
    let files_touched = serde_json::to_string(&targets)?;
    let submitted_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let decided_at = now.format(&time::format_description::well_known::Rfc3339)?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_hash, decision, approver,
            detail, files_touched, channel, submitted_at, decided_at
         )
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11
         WHERE NOT EXISTS (
            SELECT 1 FROM ward_audit WHERE proposal_id = ?2 AND event_type = ?1
         )",
        rusqlite::params![
            coven_threads_core::AuditEventType::ProposalWindowOpened.tag(),
            pending.id.0.to_string(),
            familiar_id,
            weave_hash,
            "window-opened",
            Option::<String>::None,
            detail,
            files_touched,
            format!("{:?}", pending.channel).to_lowercase(),
            submitted_at,
            decided_at,
        ],
    )
    .context("appending proposal_window_opened audit")?;
    Ok(())
}

#[derive(Debug)]
struct InvalidScheduledSubmissionAuthority(String);

impl std::fmt::Display for InvalidScheduledSubmissionAuthority {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for InvalidScheduledSubmissionAuthority {}

fn invalid_submission_authority(message: impl Into<String>) -> anyhow::Error {
    InvalidScheduledSubmissionAuthority(message.into()).into()
}

fn invalid_scheduled_submission_authority(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<InvalidScheduledSubmissionAuthority>()
        .is_some()
}

fn legacy_submission_authority(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<()> {
    let (decision, tier) =
        match PendingReviewKind::from_stored_value(document.review_kind.as_deref()) {
            Some(PendingReviewKind::Coherence) => (
                "staged:coherence",
                Some(u8::from(ward::Tier::Reviewed).to_string()),
            ),
            Some(PendingReviewKind::Authority) => ("staged:authority", None),
            None => {
                return Err(invalid_submission_authority(
                    "legacy proposal review lane is invalid",
                ))
            }
        };
    if document.auto_regression_evidence.is_some() {
        return Err(invalid_submission_authority(
            "legacy proposals cannot carry AUTO submission authority",
        ));
    }
    let pending = document.pending();
    let targets = serde_json::to_string(
        &pending
            .edits
            .iter()
            .map(|edit| edit.surface.as_str())
            .collect::<Vec<_>>(),
    )?;
    let staged_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let (count, familiar, matching): (i64, Option<String>, i64) = conn
        .query_row(
            "SELECT COUNT(*), MAX(familiar_id), COALESCE(SUM(
                 decision = ?2 AND approver IS NULL AND thread_id = ?3
                 AND submitted_at = ?4 AND decided_at = ?4 AND channel = ?5
                 AND files_touched = ?6 AND CAST(tier AS TEXT) IS ?7
                 AND typeof(ward_hash) = 'blob' AND length(ward_hash) = 32
                 AND detail IS NULL
             ), 0)
             FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
            rusqlite::params![
                pending.id.to_string(),
                decision,
                pending.thread_id.0.to_string(),
                staged_at,
                format!("{:?}", pending.channel).to_lowercase(),
                targets,
                tier,
            ],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(submission_evidence_column_error)?;
    if count != 1
        || matching != 1
        || familiar
            .as_deref()
            .is_none_or(|id| crate::threads_gate::familiar_weave_id(id) != pending.familiar_id)
    {
        return Err(invalid_submission_authority(
            "legacy proposal requires exactly one matching original submission receipt",
        ));
    }
    Ok(())
}

fn validate_legacy_submission_document(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<()> {
    match legacy_submission_authority(conn, document) {
        Err(error)
            if invalid_scheduled_submission_authority(&error)
                && (document.decision_state.is_some()
                    || conn.query_row(
                        "SELECT EXISTS(
                             SELECT 1 FROM ward_audit WHERE proposal_id = ?1
                             AND decision = 'proposal-apply-intent'
                         )",
                        [document.pending().id.to_string()],
                        |row| row.get::<_, bool>(0),
                    )?) =>
        {
            Err(HistoricalDecisionReviewRequired(
                "legacy submission receipt is invalid; existing apply evidence requires review",
            )
            .into())
        }
        result => result,
    }
}

fn legacy_submission_preflight_response(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    path: &Path,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ApiResponse>> {
    match validate_legacy_submission_document(conn, document) {
        Ok(()) => Ok(None),
        Err(error) if error.is::<HistoricalDecisionReviewRequired>() => json_response(
            409,
            &json!({
                "blocked": true,
                "why": "proposal-decision-review-required",
                "proposalId": document.pending().id.to_string(),
                "terminal": false,
                "error": error.to_string(),
            }),
        )
        .map(Some),
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            let quarantine =
                crate::proposal_store::quarantine(coven_home, path, "submission-receipt")?;
            json_response(
                409,
                &json!({
                    "blocked": true,
                    "why": "proposal-submission-receipt-invalid",
                    "proposalId": document.pending().id.to_string(),
                    "quarantined": true,
                    "quarantinePath": quarantine.map(|path| path.display().to_string()),
                    "error": error.to_string(),
                }),
            )
            .map(Some)
        }
        Err(error) => Err(error),
    }
}

fn scheduled_submission_authority(
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
) -> Result<(String, Vec<u8>)> {
    scheduled_submission_authority_inner(
        conn,
        proposal,
        identity_evidence,
        auto_regression_evidence,
        None,
    )
}

fn scheduled_submission_authority_for_document(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<(String, Vec<u8>)> {
    scheduled_submission_authority_inner(
        conn,
        document
            .scheduled()
            .context("submission receipt requires a scheduled proposal")?,
        document.identity_evidence,
        document.auto_regression_evidence,
        Some((coven_home, document)),
    )
}

enum ScheduledSubmissionValidation {
    Verified,
    Reject(ScheduledSubmissionRejection),
}

enum ScheduledSubmissionRejection {
    OpenedWindow(OpenedWindowRejectionProof),
    AutoRegression(AutoRegressionRejectionProof),
}

struct AutoRegressionRejectionProof {
    familiar_id: String,
    weave_hash: Vec<u8>,
    why: &'static str,
    close_reason: coven_threads_core::WindowCloseReason,
}

struct OpenedWindowRejectionProof {
    opened: ProposalWindowContext,
    approval_path_label: String,
}

struct RecordedOpenedWindow {
    familiar_id: String,
    weave_hash: Vec<u8>,
    detail: String,
    files_touched: String,
    channel: String,
    submitted_at: String,
    decided_at: String,
    decision: String,
    approver: Option<String>,
    thread_id: Option<String>,
}

fn validate_proposal_submission_document(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<ScheduledSubmissionValidation> {
    if document.scheduled().is_none() {
        validate_legacy_submission_document(conn, document)?;
        return Ok(ScheduledSubmissionValidation::Verified);
    }
    match scheduled_submission_authority_for_document(coven_home, conn, document) {
        Ok(_) => Ok(ScheduledSubmissionValidation::Verified),
        Err(error) if invalid_scheduled_submission_authority(&error) => {
            rejection_only_submission_proof(coven_home, conn, document)?
                .map(ScheduledSubmissionValidation::Reject)
                .ok_or(error)
        }
        Err(error) => Err(error),
    }
}

fn rejection_only_submission_proof(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ScheduledSubmissionRejection>> {
    if let Some(proof) = opened_window_rejection_proof(conn, document)? {
        return Ok(Some(ScheduledSubmissionRejection::OpenedWindow(proof)));
    }
    Ok(auto_regression_rejection_proof(coven_home, conn, document)?
        .map(ScheduledSubmissionRejection::AutoRegression))
}

fn submission_evidence_column_error(error: rusqlite::Error) -> anyhow::Error {
    match error {
        error @ (rusqlite::Error::InvalidColumnType(..)
        | rusqlite::Error::FromSqlConversionFailure(..)
        | rusqlite::Error::IntegralValueOutOfRange(..)
        | rusqlite::Error::QueryReturnedNoRows) => invalid_submission_authority(format!(
            "original submission evidence is invalid: {error}"
        )),
        error => anyhow::Error::new(error).context("loading original submission evidence"),
    }
}

fn original_submission_detail(
    conn: &rusqlite::Connection,
    pending: &coven_threads_core::PendingProposal,
) -> Result<Value> {
    let id = pending.id.to_string();
    let (detail, receipt_thread, receipt_decision, receipt_approver, receipt_decided_at): (
        String,
        Option<String>,
        String,
        Option<String>,
        String,
    ) = conn
        .query_row(
            "SELECT detail, thread_id, decision, approver, decided_at FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_submitted' LIMIT 1",
            [&id],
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
        .map_err(submission_evidence_column_error)?;
    let staged_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let thread_id = pending.thread_id.0.to_string();
    if receipt_thread.as_deref() != Some(thread_id.as_str())
        || receipt_decision != "staged:scheduled"
        || receipt_approver.is_some()
        || receipt_decided_at != staged_at
    {
        return Err(invalid_submission_authority(
            "original submission provenance does not match the scheduled proposal",
        ));
    }
    serde_json::from_str(&detail).map_err(|error| {
        invalid_submission_authority(format!("original submission detail is invalid: {error}"))
    })
}

fn opened_window_rejection_proof(
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<OpenedWindowRejectionProof>> {
    let Some(scheduled) = document.scheduled() else {
        return Ok(None);
    };
    if document.review_kind.is_some()
        || document.decision_state.is_some()
        || scheduled.veto_deadline().is_some()
        || !matches!(
            scheduled.classification().approval_path,
            coven_threads_core::ApprovalPath::HumanApproval
                | coven_threads_core::ApprovalPath::HumanApprovalWithRationale
        )
    {
        return Ok(None);
    }
    let id = document.pending().id.to_string();
    let (openings, has_intent): (i64, bool) = conn.query_row(
        "SELECT COUNT(*), EXISTS (
             SELECT 1 FROM ward_audit WHERE proposal_id = ?1
             AND decision = 'proposal-apply-intent'
         ) FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'",
        [&id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if openings != 1 || has_intent {
        return Ok(None);
    }
    let receipt = original_submission_detail(conn, document.pending())?;
    let classification = receipt.get("classification").ok_or_else(|| {
        invalid_submission_authority("original submission classification is missing")
    })?;
    let classification: coven_threads_core::ProposalClassification =
        serde_json::from_value(classification.clone()).map_err(|error| {
            invalid_submission_authority(format!("original classification is invalid: {error}"))
        })?;
    // Reconstruct only to prove the original receipt. This value never enters
    // execution or replaces the contradictory on-disk proposal.
    let original = crate::proposal_scheduler::ScheduledProposal::try_new(
        scheduled.pending().clone(),
        classification,
        scheduled.materialized_diff().clone(),
    )
    .map_err(|error| {
        invalid_submission_authority(format!(
            "original scheduled authority is invalid: {error:#}"
        ))
    })?;
    if original.veto_deadline().is_none() || original.earliest_close().is_none() {
        return Ok(None);
    }
    let mut without_path_change = scheduled.classification().clone();
    without_path_change.approval_path = original.classification().approval_path.clone();
    if serde_json::to_value(&without_path_change)?
        != serde_json::to_value(original.classification())?
    {
        return Ok(None);
    }
    let (familiar_id, weave_hash) = match scheduled_submission_authority(
        conn,
        &original,
        document.identity_evidence,
        document.auto_regression_evidence,
    ) {
        Ok(authority) => authority,
        Err(error)
            if error
                .downcast_ref::<HistoricalDecisionReviewRequired>()
                .is_some() =>
        {
            return Err(invalid_submission_authority(
                "original opened-window receipt lacks a bound current identity record",
            ));
        }
        Err(error) => return Err(error),
    };
    original_opened_window_proof(conn, &original, familiar_id, weave_hash).map(Some)
}

fn original_opened_window_proof(
    conn: &rusqlite::Connection,
    original: &crate::proposal_scheduler::ScheduledProposal,
    familiar_id: String,
    weave_hash: Vec<u8>,
) -> Result<OpenedWindowRejectionProof> {
    let id = original.pending().id.to_string();
    let staged_at = original
        .pending()
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let (Some(deadline), Some(earliest_close)) =
        (original.veto_deadline(), original.earliest_close())
    else {
        return Err(invalid_submission_authority(
            "original window has no scheduled deadlines",
        ));
    };
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
        [&id], |row| row.get(0),
    )?;
    if count != 1 {
        return Err(invalid_submission_authority(
            "original window requires exactly one opening",
        ));
    }
    let opened = conn
        .query_row(
            "SELECT familiar_id, ward_hash, detail, files_touched, channel, submitted_at,
                    decided_at, decision, approver, thread_id
             FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_window_opened'",
            [&id],
            |row| {
                Ok(RecordedOpenedWindow {
                    familiar_id: row.get(0)?,
                    weave_hash: row.get(1)?,
                    detail: row.get(2)?,
                    files_touched: row.get(3)?,
                    channel: row.get(4)?,
                    submitted_at: row.get(5)?,
                    decided_at: row.get(6)?,
                    decision: row.get(7)?,
                    approver: row.get(8)?,
                    thread_id: row.get(9)?,
                })
            },
        )
        .map_err(submission_evidence_column_error)?;
    let targets: Vec<String> = serde_json::from_str(&opened.files_touched).map_err(|error| {
        invalid_submission_authority(format!("original window targets are invalid: {error}"))
    })?;
    let expected_targets: Vec<&str> = original
        .pending()
        .edits
        .iter()
        .map(|edit| edit.surface.as_str())
        .collect();
    let format = time::format_description::well_known::Rfc3339;
    let opened_at = time::OffsetDateTime::parse(&opened.decided_at, &format).map_err(|error| {
        invalid_submission_authority(format!("original window time is invalid: {error}"))
    })?;
    let label = original.classification().approval_path.display_label();
    let expected_detail =
        committed_opening_detail(original.classification(), deadline, earliest_close);
    let detail: Value = serde_json::from_str(&opened.detail).map_err(|error| {
        invalid_submission_authority(format!("original window detail is invalid: {error}"))
    })?;
    if opened.familiar_id != familiar_id
        || opened.weave_hash != weave_hash
        || targets != expected_targets
        || opened.channel != format!("{:?}", original.pending().channel).to_lowercase()
        || opened.submitted_at != staged_at
        || opened_at < original.pending().staged_at
        || opened.decision != "window-opened"
        || opened.approver.is_some()
        || opened.thread_id.is_some()
        || detail != serde_json::to_value(expected_detail)?
    {
        return Err(invalid_submission_authority(
            "original opened window does not match its complete submission authority",
        ));
    }
    Ok(OpenedWindowRejectionProof {
        opened: ProposalWindowContext {
            familiar_id,
            weave_hash,
        },
        approval_path_label: label.to_string(),
    })
}

fn auto_regression_rejection_proof(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<AutoRegressionRejectionProof>> {
    let Some(scheduled) = document.scheduled().filter(|proposal| {
        matches!(
            proposal.classification().approval_path,
            coven_threads_core::ApprovalPath::AutoRegression { .. }
        )
    }) else {
        return Ok(None);
    };
    if document.review_kind.is_some() || document.decision_state.is_some() {
        return Ok(None);
    }
    let has_intent: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ward_audit WHERE proposal_id=?1 AND decision='proposal-apply-intent')",
        [document.pending().id.to_string()], |row| row.get(0),
    )?;
    if has_intent {
        return Ok(None);
    }
    let receipt = original_submission_detail(conn, document.pending())?;
    let Some(original) = receipt.get("autoRegressionEvidence") else {
        return Ok(None);
    };
    let original: [u8; 32] = serde_json::from_value(original.clone()).map_err(|error| {
        invalid_submission_authority(format!(
            "original AUTO receipt evidence is invalid: {error}"
        ))
    })?;
    if document.auto_regression_evidence == Some(original) {
        return Ok(None);
    }
    let (familiar_id, weave_hash) = scheduled_submission_authority(
        conn,
        scheduled,
        document.identity_evidence,
        Some(original),
    )?;
    if scheduled.veto_deadline().is_some() {
        original_opened_window_proof(conn, scheduled, familiar_id.clone(), weave_hash.clone())?;
    } else if proposal_window_opened(conn, &document.pending().id.to_string())? {
        return Err(invalid_submission_authority(
            "no-window AUTO receipt has contradictory opening history",
        ));
    }
    let authority_error = |error: anyhow::Error| {
        if proposal_authority_read_failure(&error) {
            error
        } else {
            invalid_submission_authority(format!(
                "original AUTO authority cannot be proven: {error:#}"
            ))
        }
    };
    if human_familiar_id_for_weave(coven_home, document.pending().familiar_id)
        .map_err(authority_error)?
        .as_deref()
        != Some(&familiar_id)
    {
        return Err(invalid_submission_authority(
            "contradictory AUTO evidence has no matching live familiar authority",
        ));
    }
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let Some(config) = ward::WardConfig::load(&workspace).map_err(authority_error)? else {
        return Err(invalid_submission_authority(
            "contradictory AUTO evidence has no live Ward authority",
        ));
    };
    // A changed copy can justify rejection only when the original, fully bound
    // receipt still replays. Neither the receipt nor the executable envelope is rewritten.
    if let Err((reason, _)) = revalidate_auto_regression_evidence(&config, document, original) {
        return Err(invalid_submission_authority(format!(
            "original AUTO commitment cannot replay contradictory evidence: {reason}"
        )));
    }
    let (why, close_reason) = if document.auto_regression_evidence.is_none() {
        (
            "proposal-auto-regression-unavailable",
            coven_threads_core::WindowCloseReason::RevalidationFailed,
        )
    } else {
        (
            "proposal-auto-regression-evidence-diverged",
            coven_threads_core::WindowCloseReason::EvidenceDiverged,
        )
    };
    Ok(Some(AutoRegressionRejectionProof {
        familiar_id,
        weave_hash,
        why,
        close_reason,
    }))
}

fn historical_submission_identity_is_bound(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<bool> {
    let request = document.decision_request.as_ref();
    let applying = document.decision_state.as_ref();
    let Some(decision) = request
        .map(|request| proposal_reservation_decision(&request.decision, request.expired))
        .or_else(|| applying.map(|applying| applying.decision.clone()))
    else {
        return Ok(false);
    };
    let proposal_id = document.pending().id.to_string();
    let origin =
        match trusted_decision_approver(conn, &proposal_id, &decision, request, applying.is_some())
        {
            Ok(origin) => origin,
            Err(error)
                if invalid_proposal_decision_origin(&error)
                    || error
                        .downcast_ref::<HistoricalDecisionReviewRequired>()
                        .is_some() =>
            {
                return Ok(false)
            }
            Err(error) => return Err(error),
        };
    if origin == TrustedProposalDecisionOrigin::Expiry {
        return Ok(true);
    }
    if !matches!(
        origin,
        TrustedProposalDecisionOrigin::Legacy | TrustedProposalDecisionOrigin::HistoricalRequest
    ) {
        return Ok(false);
    }
    let Some(applying) = applying.filter(|applying| applying.baseline_snapshot.is_some()) else {
        return Ok(false);
    };
    let Some(intent) = load_proposal_apply_intent(conn, &proposal_id)? else {
        return Ok(false);
    };
    if intent.state != *applying {
        return Ok(false);
    }
    let familiar_id = human_familiar_id_for_weave(coven_home, document.pending().familiar_id)?
        .context("historical submission familiar is unavailable")?;
    let workspace = crate::cockpit_sources::familiar_workspace(coven_home, &familiar_id);
    let config =
        ward::WardConfig::load(&workspace)?.context("historical submission Ward is unavailable")?;
    let baselines = proposal_recovery_baselines(
        conn,
        &familiar_id,
        document.pending(),
        applying,
        ProposalRecoveryVersion::V3,
    )?;
    let commitment = proposal_recovery_commitment(
        &config,
        document,
        ProposalRecoveryContext {
            coven_home,
            workspace: &workspace,
            familiar_id: &familiar_id,
            authorization: &authorization_from_writer(&document.pending().writer),
            baseline_snapshot: &baselines,
            identity_context: None,
            require_bound_identity_context: false,
            version: ProposalRecoveryVersion::V3,
        },
    )?;
    Ok(commitment == applying.recovery_commitment)
}

fn scheduled_submission_authority_inner(
    conn: &rusqlite::Connection,
    proposal: &crate::proposal_scheduler::ScheduledProposal,
    identity_evidence: Option<[u8; 32]>,
    auto_regression_evidence: Option<[u8; 32]>,
    recovery: Option<(&Path, &ProposalEnvelopeDocument)>,
) -> Result<(String, Vec<u8>)> {
    let pending = proposal.pending();
    let targets: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let submission_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
        [pending.id.0.to_string()],
        |row| row.get(0),
    )?;
    if submission_count != 1 {
        return Err(invalid_submission_authority(
            "scheduled proposal must have exactly one submission receipt",
        ));
    }
    let (familiar_id, weave_hash, detail, files_touched, channel, submitted_at): (
        String,
        Vec<u8>,
        String,
        String,
        String,
        String,
    ) = match conn.query_row(
        "SELECT familiar_id, ward_hash, detail, files_touched, channel, submitted_at
             FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'
             LIMIT 1",
        [pending.id.0.to_string()],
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
    ) {
        Ok(receipt) => receipt,
        Err(
            error @ (rusqlite::Error::InvalidColumnType(..)
            | rusqlite::Error::FromSqlConversionFailure(..)
            | rusqlite::Error::IntegralValueOutOfRange(..)
            | rusqlite::Error::QueryReturnedNoRows),
        ) => {
            return Err(invalid_submission_authority(format!(
                "scheduled proposal submission receipt is invalid: {error}"
            )));
        }
        Err(error) => {
            return Err(error).context("loading scheduled proposal submission receipt");
        }
    };
    if crate::threads_gate::familiar_weave_id(&familiar_id) != pending.familiar_id {
        return Err(invalid_submission_authority(
            "scheduled proposal submission familiar does not match its pending envelope",
        ));
    }
    if weave_hash.len() != 32 {
        return Err(invalid_submission_authority(
            "scheduled proposal submission weave hash is not a SHA-256 digest",
        ));
    }
    let expected_detail = crate::threads_gate::scheduled_submission_detail(
        proposal,
        identity_evidence,
        auto_regression_evidence,
    );
    let mut recorded_detail: Value = serde_json::from_str(&detail).map_err(|error| {
        invalid_submission_authority(format!(
            "scheduled proposal submission detail is invalid: {error}"
        ))
    })?;
    if let Some(binding) = recorded_detail
        .as_object_mut()
        .and_then(|d| d.remove("windowReplayV1"))
    {
        if !binding
            .as_str()
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            || proposal.veto_deadline().is_none()
        {
            return Err(invalid_submission_authority(
                "invalid window replay binding",
            ));
        }
        let retained: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
              WHERE r.proposal_id=?1 AND a.proposal_id=r.proposal_id AND a.event_type='proposal_submitted')",
            [pending.id.to_string()],
            |row| row.get(0),
        )?;
        if !retained {
            return Err(invalid_submission_authority(
                "missing bound window replay record",
            ));
        }
    }
    if auto_regression_evidence.is_none()
        && !matches!(
            proposal.classification().approval_path,
            coven_threads_core::ApprovalPath::AutoRegression { .. }
        )
        && recorded_detail.get("autoRegressionEvidence") == Some(&Value::Null)
    {
        recorded_detail
            .as_object_mut()
            .expect("field requires object")
            .remove("autoRegressionEvidence");
    }
    if recorded_detail != expected_detail {
        let mut historical_detail = expected_detail.clone();
        historical_detail
            .as_object_mut()
            .expect("submission detail is an object")
            .remove("identity_evidence");
        if recorded_detail != historical_detail {
            return Err(invalid_submission_authority(
                "scheduled proposal authority diverges from its submission receipt",
            ));
        }
        let identity_bound = match recovery {
            Some((home, document)) => {
                historical_submission_identity_is_bound(home, conn, document)?
            }
            None => false,
        };
        if !identity_bound {
            return Err(HistoricalDecisionReviewRequired(
                "older submission receipt requires a bound v3 apply intent or a new proposal",
            )
            .into());
        }
    }
    let recorded_targets: Vec<String> = serde_json::from_str(&files_touched).map_err(|error| {
        invalid_submission_authority(format!(
            "scheduled proposal submission targets are invalid: {error}"
        ))
    })?;
    if recorded_targets != targets {
        return Err(invalid_submission_authority(
            "scheduled proposal targets diverge from its submission receipt",
        ));
    }
    if channel != format!("{:?}", pending.channel).to_lowercase() {
        return Err(invalid_submission_authority(
            "scheduled proposal channel diverges from its submission receipt",
        ));
    }
    let expected_submitted_at = pending
        .staged_at
        .format(&time::format_description::well_known::Rfc3339)?;
    if submitted_at != expected_submitted_at {
        return Err(invalid_submission_authority(
            "scheduled proposal staged time diverges from its submission receipt",
        ));
    }
    Ok((familiar_id, weave_hash))
}

struct PendingDecisionClaim {
    path: PathBuf,
    original_path: PathBuf,
    preserve: bool,
    recovery: bool,
    request_preexisting: bool,
}

struct PendingDecisionClaimRequest<'a> {
    audit_conn: &'a rusqlite::Connection,
    decision: &'a str,
    expired: bool,
    new_request: Option<&'a ProposalDecisionRequest>,
    expiry_recovery_prevalidated: bool,
    now: time::OffsetDateTime,
}

#[derive(Debug)]
struct ProposalRevisionMismatch;

impl std::fmt::Display for ProposalRevisionMismatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal revision does not match inspected revision")
    }
}

impl std::error::Error for ProposalRevisionMismatch {}

#[derive(Debug)]
struct ProposalExpiredBeforeClaim;

impl std::fmt::Display for ProposalExpiredBeforeClaim {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal expired before the decision claim was committed")
    }
}

impl std::error::Error for ProposalExpiredBeforeClaim {}

#[derive(Debug)]
struct ProposalDecisionRequestPossiblyPersisted;

impl std::fmt::Display for ProposalDecisionRequestPossiblyPersisted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("proposal decision request may already be durable")
    }
}

impl std::error::Error for ProposalDecisionRequestPossiblyPersisted {}

fn inspect_proposal_decision_document(
    coven_home: &Path,
    proposal_id: Uuid,
) -> (bool, Option<PathBuf>, Option<ProposalEnvelopeDocument>) {
    let claim = find_any_pending_decision_claim(coven_home, &proposal_id.to_string());
    let (is_claim, path) = match claim {
        Some((path, _)) => (true, Some(path)),
        None => (
            false,
            find_pending_proposal(coven_home, proposal_id)
                .ok()
                .flatten(),
        ),
    };
    let document = path
        .as_ref()
        .and_then(|path| read_pending_proposal_file(path).ok())
        .and_then(|raw| ProposalEnvelopeDocument::parse_preflighted(&raw).ok());
    (is_claim, path, document)
}

fn release_superseded_proposal_reservations(
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
) -> Result<()> {
    for decision in ["approve", "reject"] {
        conn.execute(
            "DELETE FROM coven_ward_audit_reservations
             WHERE token = ?1
               AND NOT EXISTS (
                   SELECT 1
                   FROM temp.coven_active_ward_audit_reservation
                   WHERE token = ?1
               )",
            [format!("proposal:{proposal_id}:{decision}")],
        )
        .context("releasing superseded proposal audit reservation")?;
    }
    Ok(())
}

fn proposal_expiry_request(document: &ProposalEnvelopeDocument) -> Result<ProposalDecisionRequest> {
    Ok(ProposalDecisionRequest {
        decision: "reject".to_string(),
        rationale: None,
        claimed_at: document
            .pending()
            .staged_at
            .checked_add(time::Duration::days(
                crate::proposal_store::PENDING_PROPOSAL_RETENTION_DAYS,
            ))
            .context("proposal retention deadline overflowed")?,
        expected_revision: None,
        revision_required: false,
        expired: true,
        replacement_proposal_id: None,
        replacement_proposal_revision: None,
        decision_actor: None,
    })
}

fn bound_proposal_expiry_transition(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    document: &ProposalEnvelopeDocument,
) -> Result<Option<ProposalDecisionRequest>> {
    use rusqlite::OptionalExtension;

    let proposal_id = document.pending().id.to_string();
    let expiry_request = proposal_expiry_request(document)?;
    let expiry_purpose = bound_proposal_decision_purpose("proposal-expiry", &expiry_request)?;
    if document.decision_request.as_ref() == Some(&expiry_request)
        && document.decision_state.is_none()
    {
        let bound: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM coven_ward_audit_reservations
             WHERE token = ?1 AND purpose = ?2)",
            rusqlite::params![format!("proposal:{proposal_id}:expiry"), expiry_purpose],
            |row| row.get(0),
        )?;
        return Ok(bound.then_some(expiry_request));
    }
    let request = document.decision_request.as_ref();
    if request.is_some_and(|request| request.expired) {
        return Ok(None);
    }
    let Some(decision) = request
        .map(|request| request.decision.as_str())
        .or_else(|| {
            document
                .decision_state
                .as_ref()
                .map(|state| state.decision.as_str())
        })
    else {
        return Ok(None);
    };
    let marker = format!("|superseded-by:{expiry_purpose}");
    let purpose: Option<String> = conn
        .query_row(
            "SELECT purpose FROM coven_ward_audit_reservations WHERE token = ?1",
            [format!("proposal:{proposal_id}:{decision}")],
            |row| row.get(0),
        )
        .optional()
        .context("loading superseded proposal authority")?;
    let Some(original_purpose) = purpose
        .as_deref()
        .and_then(|purpose| purpose.strip_suffix(&marker))
    else {
        return Ok(None);
    };
    let origin = match trusted_decision_approver_for_purpose(
        conn,
        &proposal_id,
        decision,
        request,
        document.decision_state.is_some(),
        original_purpose,
    ) {
        Ok(origin) => origin,
        Err(error) if invalid_proposal_decision_origin(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    // The marker transfers terminal authority, never permission to resume the
    // old write. Recheck the bound intent and before-images before consuming it.
    Ok(
        proposal_recovery_is_proven_unapplied_with_origin(coven_home, conn, document, Some(origin))
            .then_some(expiry_request),
    )
}

fn mark_proposal_reservations_superseded_by_expiry(
    conn: &rusqlite::Connection,
    proposal_id: &str,
    expiry_purpose: &str,
) -> Result<()> {
    let marker = format!("|superseded-by:{expiry_purpose}");
    conn.execute(
        "UPDATE coven_ward_audit_reservations
         SET reserved_bytes = 0,
             purpose = CASE
                 WHEN purpose LIKE '%' || ?3 THEN purpose
                 ELSE purpose || ?3
             END
         WHERE token IN (?1, ?2)",
        rusqlite::params![
            format!("proposal:{proposal_id}:approve"),
            format!("proposal:{proposal_id}:reject"),
            marker,
        ],
    )
    .context("marking superseded proposal reservation capacity for expiry")?;
    Ok(())
}

fn release_terminal_proposal_reservations(
    conn: &rusqlite::Connection,
    proposal_id: Uuid,
) -> Result<()> {
    for decision in ["approve", "reject", "expiry"] {
        conn.execute(
            "DELETE FROM coven_ward_audit_reservations
             WHERE token = ?1
               AND NOT EXISTS (
                   SELECT 1
                   FROM temp.coven_active_ward_audit_reservation
                   WHERE token = ?1
               )",
            [format!("proposal:{proposal_id}:{decision}")],
        )
        .context("releasing terminal proposal audit reservation")?;
    }
    Ok(())
}

fn proposal_reservation_decision(decision: &str, expired: bool) -> String {
    if expired {
        return "expiry".to_string();
    }
    decision.to_string()
}

impl PendingDecisionClaim {
    fn acquire(
        coven_home: &Path,
        proposal_id: Uuid,
        request: PendingDecisionClaimRequest<'_>,
    ) -> Result<Option<Self>> {
        let PendingDecisionClaimRequest {
            audit_conn,
            decision,
            expired,
            new_request,
            expiry_recovery_prevalidated,
            now,
        } = request;
        if let Some((path, claimed_decision)) =
            find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
        {
            let suffix = format!(".{claimed_decision}.deciding");
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .context("proposal decision claim has a non-utf8 filename")?;
            let original_name = file_name
                .strip_suffix(&suffix)
                .context("proposal decision claim has an invalid suffix")?;
            let original_path = path.with_file_name(original_name);
            let raw = read_pending_proposal_file(&path)
                .with_context(|| format!("reading pending proposal claim {}", path.display()))?;
            let mut document = ProposalEnvelopeDocument::parse_preflighted(&raw)
                .context("parsing pending proposal claim before decision recovery")?;
            drop(raw);
            if !expired && proposal_retention_expired(coven_home, audit_conn, &document, now)? {
                return Err(ProposalExpiredBeforeClaim.into());
            }
            if expired {
                let request_preexisting = document
                    .decision_request
                    .as_ref()
                    .is_some_and(|request| request.expired);
                anyhow::ensure!(
                    expiry_recovery_prevalidated,
                    "proposal expiry recovery was not validated before authority supersession"
                );
                document.decision_state = None;
                document.decision_request = Some(
                    new_request
                        .cloned()
                        .or_else(|| {
                            document
                                .decision_request
                                .clone()
                                .filter(|request| request.expired)
                        })
                        .context("terminal expiry lacks a server-owned decision request")?,
                );
                let body = document.serialize_with_decision(
                    document.decision_request.as_ref(),
                    document.decision_state.as_ref(),
                )?;
                crate::proposal_store::replace_existing_for_terminal_decision(&path, &body)
                    .context(ProposalDecisionRequestPossiblyPersisted)?;
                let expiry_path =
                    original_path.with_file_name(format!("{original_name}.reject.deciding"));
                if path != expiry_path {
                    crate::proposal_store::rename_existing(&path, &expiry_path)
                        .with_context(|| {
                            format!(
                                "reclaiming pending proposal {} for terminal expiry",
                                path.display()
                            )
                        })
                        .context(ProposalDecisionRequestPossiblyPersisted)?;
                }
                return Ok(Some(Self {
                    path: expiry_path,
                    original_path,
                    preserve: false,
                    recovery: true,
                    request_preexisting,
                }));
            }
            if claimed_decision != decision {
                anyhow::bail!("proposal is already claimed for {claimed_decision}, not {decision}");
            }
            return Ok(Some(Self {
                original_path,
                path,
                preserve: false,
                recovery: true,
                request_preexisting: document.decision_request.is_some(),
            }));
        }

        let Some(original_path) = find_pending_proposal(coven_home, proposal_id)? else {
            return Ok(None);
        };
        let file_name = original_path
            .file_name()
            .and_then(|name| name.to_str())
            .context("pending proposal has a non-utf8 filename")?;
        let path = original_path.with_file_name(format!("{file_name}.{decision}.deciding"));
        let raw = read_pending_proposal_file(&original_path)
            .with_context(|| format!("reading pending proposal {}", original_path.display()))?;
        let mut document = ProposalEnvelopeDocument::parse_preflighted(&raw)
            .context("parsing pending proposal before decision claim")?;
        drop(raw);
        let request_preexisting = document
            .decision_request
            .as_ref()
            .is_some_and(|request| !expired || request.expired);
        if !expired && proposal_retention_expired(coven_home, audit_conn, &document, now)? {
            return Err(ProposalExpiredBeforeClaim.into());
        }
        if expired {
            anyhow::ensure!(
                expiry_recovery_prevalidated,
                "proposal expiry recovery was not validated before authority supersession"
            );
            document.decision_state = None;
            document.decision_request = Some(
                new_request
                    .cloned()
                    .or_else(|| {
                        document
                            .decision_request
                            .clone()
                            .filter(|request| request.expired)
                    })
                    .context("terminal expiry lacks a server-owned decision request")?,
            );
        } else if document.decision_request.is_none() {
            let new_request =
                new_request.context("new proposal decision lacks its planned request")?;
            if let Some(expected_revision) = new_request.expected_revision.as_deref() {
                if document.revision()? != expected_revision {
                    return Err(ProposalRevisionMismatch.into());
                }
            }
            document.decision_request = Some(new_request.clone());
        }
        let body = document.serialize_with_decision(
            document.decision_request.as_ref(),
            document.decision_state.as_ref(),
        )?;
        if decision == "reject" {
            crate::proposal_store::replace_existing_for_terminal_decision(&original_path, &body)
                .context(ProposalDecisionRequestPossiblyPersisted)?;
        } else {
            crate::proposal_store::replace_existing(&original_path, &body)
                .context(ProposalDecisionRequestPossiblyPersisted)?;
        }
        crate::proposal_store::rename_existing(&original_path, &path)
            .with_context(|| {
                format!(
                    "claiming pending proposal {} as {}",
                    original_path.display(),
                    path.display()
                )
            })
            .context(ProposalDecisionRequestPossiblyPersisted)?;
        Ok(Some(Self {
            path,
            original_path,
            preserve: false,
            recovery: false,
            request_preexisting,
        }))
    }

    fn preserve(&mut self) {
        self.preserve = true;
    }

    fn consume(&mut self) -> Result<()> {
        crate::proposal_store::remove_existing(&self.path)
            .with_context(|| format!("removing proposal decision claim {}", self.path.display()))?;
        self.preserve = true;
        Ok(())
    }

    fn restore_pending(&mut self, document: &ProposalEnvelopeDocument) -> Result<()> {
        let body = document.serialize_with_decision(None, None)?;
        crate::proposal_store::replace_existing(&self.path, &body)?;
        crate::proposal_store::rename_existing(&self.path, &self.original_path).with_context(
            || {
                format!(
                    "restoring proposal decision claim {} to {}",
                    self.path.display(),
                    self.original_path.display()
                )
            },
        )?;
        self.preserve = true;
        Ok(())
    }
}

impl Drop for PendingDecisionClaim {
    fn drop(&mut self) {
        if !self.preserve && self.path.exists() {
            let _ = crate::proposal_store::rename_existing(&self.path, &self.original_path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProposalDecisionRequest {
    decision: String,
    rationale: Option<String>,
    claimed_at: time::OffsetDateTime,
    #[serde(default)]
    expected_revision: Option<String>,
    #[serde(default)]
    revision_required: bool,
    #[serde(default, skip_serializing_if = "bool_is_false")]
    expired: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement_proposal_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacement_proposal_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    decision_actor: Option<String>,
}

#[derive(Debug)]
struct HistoricalDecisionReviewRequired(&'static str);

impl std::fmt::Display for HistoricalDecisionReviewRequired {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "historical decision requires renewed review: {}",
            self.0
        )
    }
}

impl std::error::Error for HistoricalDecisionReviewRequired {}

fn bool_is_false(value: &bool) -> bool {
    !*value
}

impl ProposalDecisionRequest {
    fn validate_replacement_intent(&self) -> Result<()> {
        match (
            self.replacement_proposal_id,
            self.replacement_proposal_revision.as_deref(),
        ) {
            (None, None) => Ok(()),
            (Some(_), Some(revision)) => {
                anyhow::ensure!(
                    self.decision == "reject"
                        && !self.expired
                        && revision.len() == 64
                        && revision.bytes().all(|byte| byte.is_ascii_hexdigit()),
                    "invalid persisted replacement intent"
                );
                Ok(())
            }
            _ => anyhow::bail!("incomplete persisted replacement intent"),
        }
    }

    fn replacement_intent(&self) -> Option<ProposalReplacementIntent> {
        match (
            self.replacement_proposal_id,
            self.replacement_proposal_revision.as_ref(),
        ) {
            (Some(proposal_id), Some(proposal_revision)) => Some(ProposalReplacementIntent {
                proposal_id,
                proposal_revision: proposal_revision.clone(),
            }),
            _ => None,
        }
    }
}

#[cfg(feature = "threads-test-clock")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeterministicThreadsClockRequest {
    capability: String,
    #[serde(with = "time::serde::rfc3339")]
    now: time::OffsetDateTime,
}

#[cfg(feature = "threads-test-clock")]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeterministicThreadsTickRequest {
    capability: String,
    #[serde(default)]
    workers: Option<u8>,
}

#[cfg(test)]
fn proposal_decision_request(raw_value: &Value) -> Result<Option<ProposalDecisionRequest>> {
    raw_value
        .get("decisionRequest")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("proposal decision request is corrupt")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProposalRecoveryVersion {
    HistoricalV2,
    V3,
}

fn proposal_recovery_version(
    origin: &TrustedProposalDecisionOrigin,
    applying: &ProposalApplyingState,
) -> Result<ProposalRecoveryVersion> {
    if applying.baseline_snapshot.is_some() {
        return Ok(ProposalRecoveryVersion::V3);
    }
    anyhow::ensure!(
        matches!(
            origin,
            TrustedProposalDecisionOrigin::Legacy
                | TrustedProposalDecisionOrigin::HistoricalRequest
        ),
        "current decision cannot downgrade to a historical v2 recovery commitment"
    );
    Ok(ProposalRecoveryVersion::HistoricalV2)
}

fn proposal_recovery_baselines(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    pending: &coven_threads_core::PendingProposal,
    applying: &ProposalApplyingState,
    version: ProposalRecoveryVersion,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    match version {
        ProposalRecoveryVersion::V3 => reload_proposal_baselines(
            conn,
            familiar_id,
            applying
                .baseline_snapshot
                .as_ref()
                .context("v3 recovery requires its baseline snapshot")?,
        ),
        ProposalRecoveryVersion::HistoricalV2 => pending
            .edits
            .iter()
            .map(|edit| {
                let target = edit.surface.as_str();
                Ok((
                    target.to_string(),
                    crate::threads_gate::load_baseline(conn, familiar_id, target)?,
                ))
            })
            .collect(),
    }
}

struct ProposalRecoveryContext<'a> {
    coven_home: &'a Path,
    workspace: &'a Path,
    familiar_id: &'a str,
    authorization: &'a ward::Authorization,
    baseline_snapshot: &'a BTreeMap<String, Option<Vec<u8>>>,
    identity_context: Option<&'a coven_threads_core::CandidateIdentityContext>,
    require_bound_identity_context: bool,
    version: ProposalRecoveryVersion,
}

fn proposal_recovery_commitment(
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    context: ProposalRecoveryContext<'_>,
) -> Result<Vec<u8>> {
    let ProposalRecoveryContext {
        coven_home,
        workspace,
        familiar_id,
        authorization,
        baseline_snapshot,
        identity_context,
        require_bound_identity_context,
        version,
    } = context;
    let mut hasher = blake3::Hasher::new();
    let config_bytes = match version {
        ProposalRecoveryVersion::HistoricalV2 => {
            hasher.update(b"coven:proposal-decision-recovery:v2");
            config.historical_recovery_v2_bytes()?
        }
        ProposalRecoveryVersion::V3 => {
            hasher.update(b"coven:proposal-decision-recovery:v3");
            serde_json::to_vec(config).context("serializing Ward config")?
        }
    };
    hasher.update(&(config_bytes.len() as u64).to_be_bytes());
    hasher.update(&config_bytes);
    let authority_bytes = document.authority_bytes()?;
    hasher.update(&(authority_bytes.len() as u64).to_be_bytes());
    hasher.update(&authority_bytes);
    for (surface, baseline) in baseline_snapshot {
        hasher.update(&(surface.len() as u64).to_be_bytes());
        hasher.update(surface.as_bytes());
        match baseline {
            Some(bytes) => {
                hasher.update(&[1]);
                hasher.update(&(bytes.len() as u64).to_be_bytes());
                hasher.update(bytes);
            }
            None => {
                hasher.update(&[0]);
            }
        };
    }
    if config.identity_invariant_set()?.is_some() {
        let live_identity_context;
        let identity_context = match identity_context {
            Some(identity_context) => identity_context,
            None if require_bound_identity_context => {
                anyhow::bail!("validated candidate identity context is required")
            }
            None => {
                live_identity_context = crate::ward_identity::candidate_identity_context(
                    coven_home,
                    familiar_id,
                    workspace,
                    config,
                    &staged_edits_to_ward_edits(document.pending())?,
                    authorization,
                    None,
                )
                .context("candidate identity evidence is unavailable")?;
                &live_identity_context
            }
        };
        hasher.update(b"identity-candidate-commitment");
        hasher.update(&identity_context.candidate_commitment);
    }
    Ok(hasher.finalize().as_bytes().to_vec())
}

#[derive(Debug)]
struct ProposalFinalAuthorityDrift {
    reason: &'static str,
    source: Option<anyhow::Error>,
}

impl std::fmt::Display for ProposalFinalAuthorityDrift {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.source {
            Some(source) => write!(
                formatter,
                "proposal final authority evidence changed before approved commit: {}: {source:#}",
                self.reason
            ),
            None => write!(
                formatter,
                "proposal final authority evidence changed before approved commit: {}",
                self.reason
            ),
        }
    }
}

impl std::error::Error for ProposalFinalAuthorityDrift {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|source| source.as_ref())
    }
}

fn final_authority_drift(reason: &'static str, source: Option<anyhow::Error>) -> anyhow::Error {
    ProposalFinalAuthorityDrift { reason, source }.into()
}

fn is_final_authority_drift(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<ProposalFinalAuthorityDrift>()
            .is_some()
    })
}

fn final_authority_drift_response(
    proposal_id: &str,
    terminal: bool,
    failure: &ward::ApprovedApplyFailure,
) -> Result<ApiResponse> {
    let mut body = json!({
        "blocked": true,
        "why": "proposal-revalidation-failed",
        "proposalId": proposal_id,
        "terminal": terminal,
    });
    if let ward::ApprovedApplyFailure::RolledBackCleanupFailed { targets } = failure {
        body.as_object_mut()
            .expect("proposal revalidation response is an object")
            .insert(
                "cleanupFailure".to_string(),
                json!({
                    "temporaryArtifactsRemain": true,
                    "targets": targets,
                }),
            );
    }
    json_response(409, &body)
}

fn reload_proposal_baselines(
    conn: &rusqlite::Connection,
    familiar_id: &str,
    expected: &BTreeMap<String, Option<Vec<u8>>>,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    expected
        .keys()
        .map(|surface| {
            Ok((
                surface.clone(),
                crate::threads_gate::load_baseline(conn, familiar_id, surface)?,
            ))
        })
        .collect()
}

fn revalidate_auto_regression(
    conn: &rusqlite::Connection,
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
) -> std::result::Result<(), (&'static str, coven_threads_core::WindowCloseReason)> {
    use coven_threads_core::{ApprovalPath, WindowCloseReason};
    let unavailable = || {
        (
            "proposal-auto-regression-unavailable",
            WindowCloseReason::RevalidationFailed,
        )
    };
    let diverged = (
        "proposal-auto-regression-evidence-diverged",
        WindowCloseReason::EvidenceDiverged,
    );
    let Some(scheduled) = document.scheduled().filter(|scheduled| {
        matches!(
            scheduled.classification().approval_path,
            ApprovalPath::AutoRegression { .. }
        )
    }) else {
        return if document.auto_regression_evidence.is_some() {
            Err(unavailable())
        } else {
            Ok(())
        };
    };
    let expected = document.auto_regression_evidence.ok_or_else(unavailable)?;
    revalidate_auto_regression_evidence(config, document, expected)?;
    let mut statement = conn.prepare(
        "SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
    ).map_err(|_| unavailable())?;
    let details = statement
        .query_map([scheduled.pending().id.0.to_string()], |row| {
            row.get::<_, String>(0)
        })
        .map_err(|_| unavailable())?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| unavailable())?;
    let [detail] = details.as_slice() else {
        return Err(unavailable());
    };
    let anchor: Value = serde_json::from_str(detail).map_err(|_| unavailable())?;
    if anchor.get("autoRegressionEvidence") != Some(&json!(expected)) {
        return Err(diverged);
    }
    Ok(())
}

fn revalidate_auto_regression_evidence(
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    expected: [u8; 32],
) -> std::result::Result<(), (&'static str, coven_threads_core::WindowCloseReason)> {
    use coven_threads_core::WindowCloseReason;
    let unavailable = || {
        (
            "proposal-auto-regression-unavailable",
            WindowCloseReason::RevalidationFailed,
        )
    };
    let scheduled = document.scheduled().ok_or_else(unavailable)?;
    let (current, reports) = crate::output_format_auto::regression_evidence(
        config,
        scheduled.materialized_diff(),
        &scheduled.classification().evidence_replay_hash,
        document.identity_evidence,
    )
    .map_err(|_| unavailable())?;
    let stored: Vec<crate::ward_probes::SurfaceProbeReport> =
        serde_json::from_str(document.probes.as_ref().ok_or_else(unavailable)?.get())
            .map_err(|_| unavailable())?;
    if expected != current
        || crate::output_format_auto::authoritative_projection(&stored)
            != crate::output_format_auto::authoritative_projection(&reports)
    {
        return Err((
            "proposal-auto-regression-evidence-diverged",
            WindowCloseReason::EvidenceDiverged,
        ));
    }
    Ok(())
}

fn ensure_proposal_final_authority_unchanged(
    conn: &rusqlite::Connection,
    config: &ward::WardConfig,
    document: &ProposalEnvelopeDocument,
    context: ProposalRecoveryContext<'_>,
    expected_recovery_commitment: &[u8],
) -> Result<()> {
    if !ward_config_is_unchanged(context.workspace, config)
        .map_err(|error| final_authority_drift("ward-config-unavailable", Some(error)))?
    {
        return Err(final_authority_drift("ward-config-changed", None));
    }
    let live_baselines =
        reload_proposal_baselines(conn, context.familiar_id, context.baseline_snapshot)
            .map_err(|error| final_authority_drift("baseline-evidence-unavailable", Some(error)))?;
    let current = proposal_recovery_commitment(
        config,
        document,
        ProposalRecoveryContext {
            coven_home: context.coven_home,
            workspace: context.workspace,
            familiar_id: context.familiar_id,
            authorization: context.authorization,
            baseline_snapshot: &live_baselines,
            identity_context: context.identity_context,
            require_bound_identity_context: context.require_bound_identity_context,
            version: context.version,
        },
    )
    .map_err(|error| final_authority_drift("authority-evidence-unavailable", Some(error)))?;
    if current != expected_recovery_commitment {
        return Err(final_authority_drift("authority-evidence-changed", None));
    }
    revalidate_auto_regression(conn, config, document)
        .map_err(|(reason, _)| final_authority_drift(reason, None))?;
    Ok(())
}

#[cfg(feature = "threads-test-clock")]
fn pause_threads_final_commit_fixture(coven_home: &Path) -> Result<()> {
    crate::threads_clock::pause_final_commit_if_requested(coven_home)
}

#[cfg(not(feature = "threads-test-clock"))]
fn pause_threads_final_commit_fixture(_coven_home: &Path) -> Result<()> {
    Ok(())
}

fn proposal_before_images(
    workspace: &Path,
    decisions: &[ward::Decision],
    scheduled: Option<&crate::proposal_scheduler::ScheduledProposal>,
    review_kind: PendingReviewKind,
    coherence_reports: Option<&[crate::ward_probes::SurfaceProbeReport]>,
    budget: &mut ward::WardEditBudget,
) -> Result<Vec<ProposalBeforeImage>> {
    decisions
        .iter()
        .map(|decision| {
            let target = &decision.target;
            let contents = if let Some(scheduled) = scheduled {
                let surface = scheduled
                    .materialized_diff()
                    .for_surface(&coven_threads_core::SurfaceId::new(target))
                    .with_context(|| {
                        format!("scheduled materialized diff is missing target {target}")
                    })?;
                if let Some(before) = surface.before.as_deref() {
                    budget.reserve_proposed_content(before)?;
                    Some(before.to_vec())
                } else {
                    None
                }
            } else if review_kind == PendingReviewKind::Coherence {
                let report = coherence_reports
                    .context("coherence before-images require current probe reports")?
                    .iter()
                    .find(|report| report.target == *target)
                    .with_context(|| {
                        format!("missing coherence probe report for target {target}")
                    })?;
                if report.surface != decision.resolved {
                    anyhow::bail!(
                        "coherence probe surface for {target} diverged from live Gate-2 resolution"
                    );
                }
                crate::threads_gate::read_surface_if_exists_with_budget(
                    workspace,
                    &decision.resolved,
                    budget,
                )?
            } else {
                Some(
                    crate::threads_gate::read_surface_if_exists_with_budget(
                        workspace,
                        &decision.resolved,
                        budget,
                    )?
                    .unwrap_or_default(),
                )
            };
            Ok(ProposalBeforeImage {
                target: target.clone(),
                resolved: Some(decision.resolved.clone()),
                contents: contents
                    .as_deref()
                    .map(coven_threads_core::StagedContents::from_bytes),
            })
        })
        .collect()
}

fn verify_coherence_before_images_match_reports(
    before_images: &[ProposalBeforeImage],
    reports: &[crate::ward_probes::SurfaceProbeReport],
) -> Result<()> {
    if before_images.len() != reports.len() {
        anyhow::bail!("coherence probe reports do not match approved targets");
    }
    let mut reports_by_target = BTreeMap::new();
    for report in reports {
        if reports_by_target
            .insert(report.target.as_str(), report)
            .is_some()
        {
            anyhow::bail!("duplicate coherence probe report for {}", report.target);
        }
    }
    for before in before_images {
        let report = reports_by_target
            .get(before.target.as_str())
            .with_context(|| format!("missing coherence probe report for {}", before.target))?;
        let actual_sha256 = before
            .contents
            .as_ref()
            .map(|contents| {
                contents
                    .to_bytes()
                    .map_err(anyhow::Error::msg)
                    .map(|bytes| {
                        Sha256::digest(bytes)
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>()
                    })
            })
            .transpose()?;
        if actual_sha256 != report.baseline_sha256 {
            anyhow::bail!("surface {} changed after coherence re-probe", before.target);
        }
    }
    Ok(())
}

fn proposal_expected_before(
    applying: &ProposalApplyingState,
) -> Result<BTreeMap<String, Option<Vec<u8>>>> {
    applying
        .before_images
        .iter()
        .map(|before| {
            Ok((
                before.target.clone(),
                before
                    .contents
                    .as_ref()
                    .map(|contents| contents.to_bytes().map_err(anyhow::Error::msg))
                    .transpose()?,
            ))
        })
        .collect()
}

fn proposal_expected_after(edits: &[ward::FileEdit]) -> BTreeMap<String, Option<Vec<u8>>> {
    edits
        .iter()
        .map(|edit| (edit.target.clone(), Some(edit.new_contents.clone())))
        .collect()
}

#[derive(Clone, Copy)]
struct ApprovedApplyContext<'a> {
    scheduled: Option<&'a crate::proposal_scheduler::ScheduledProposal>,
    expected_before: &'a BTreeMap<String, Option<Vec<u8>>>,
    expected_resolved: &'a BTreeMap<String, String>,
}

fn apply_after_review_approval(
    ward: &ward::Ward,
    review_kind: PendingReviewKind,
    edits: &[ward::FileEdit],
    authorization: &ward::Authorization,
    context: ApprovedApplyContext<'_>,
    mode: ward::ApprovedApplyMode,
    final_authority_check: ward::ApprovedCommitCheck<'_>,
) -> Result<ward::ApplyReport> {
    if context.scheduled.is_some() {
        return ward.apply_after_scheduled_approval_with_commit_check(
            edits,
            authorization,
            context.expected_before,
            context.expected_resolved,
            mode,
            final_authority_check,
        );
    }
    match review_kind {
        PendingReviewKind::Authority => {
            let required = context
                .expected_before
                .iter()
                .map(|(target, contents)| {
                    Ok((
                        target.clone(),
                        contents.clone().with_context(|| {
                            format!("approved target {target} has no approved before-image")
                        })?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>>>()?;
            ward.apply_after_threads_approval_with_commit_check(
                edits,
                authorization,
                &required,
                context.expected_resolved,
                mode,
                final_authority_check,
            )
        }
        PendingReviewKind::Coherence => ward.apply_after_coherence_approval_with_commit_check(
            edits,
            authorization,
            context.expected_before,
            context.expected_resolved,
            mode,
            final_authority_check,
        ),
    }
}

fn approved_bytes_by_resolved(
    report: &ward::ApplyReport,
    edits: &[ward::FileEdit],
) -> Result<BTreeMap<String, Vec<u8>>> {
    if report.changes.len() != edits.len() {
        anyhow::bail!("Ward apply report length does not match approved edits");
    }
    report
        .changes
        .iter()
        .zip(edits)
        .map(|(change, edit)| Ok((change.decision.resolved.clone(), edit.new_contents.clone())))
        .collect()
}

fn proposal_rollback_edits(applying: &ProposalApplyingState) -> Result<Vec<ward::FileEdit>> {
    applying
        .before_images
        .iter()
        .map(|before| {
            let contents = before.contents.as_ref().with_context(|| {
                format!(
                    "created target {} cannot be represented as a rollback edit",
                    before.target
                )
            })?;
            Ok(ward::FileEdit::new(
                before.target.clone(),
                contents.to_bytes().map_err(anyhow::Error::msg)?,
            ))
        })
        .collect()
}

fn persist_proposal_applying_state(
    claim_path: &Path,
    document: &ProposalEnvelopeDocument,
    request: Option<&ProposalDecisionRequest>,
    state: &ProposalApplyingState,
) -> Result<()> {
    let body = document.serialize_with_decision(request, Some(state))?;
    crate::proposal_store::replace_existing(claim_path, &body)
}

fn proposal_expected_resolved_surfaces(
    applying: &ProposalApplyingState,
    decisions: &[ward::Decision],
) -> Result<BTreeMap<String, String>> {
    let mut live = BTreeMap::new();
    for decision in decisions {
        if live
            .insert(decision.target.as_str(), decision.resolved.as_str())
            .is_some()
        {
            anyhow::bail!("duplicate Ward decision for {}", decision.target);
        }
    }
    let mut expected = BTreeMap::new();
    for before in &applying.before_images {
        let live_resolved = live
            .get(before.target.as_str())
            .with_context(|| format!("missing Ward decision for {}", before.target))?;
        let resolved = before.resolved.as_deref().unwrap_or(live_resolved);
        if resolved != *live_resolved {
            anyhow::bail!(
                "surface {} no longer has its approved Gate-2 resolution",
                before.target
            );
        }
        if expected
            .insert(before.target.clone(), resolved.to_string())
            .is_some()
        {
            anyhow::bail!("duplicate before image for {}", before.target);
        }
    }
    if expected.len() != live.len() {
        anyhow::bail!("live Ward decisions do not match approved targets");
    }
    Ok(expected)
}

fn verify_recoverable_apply_state(
    workspace: &Path,
    pending: &coven_threads_core::PendingProposal,
    applying: &ProposalApplyingState,
    decisions: &[ward::Decision],
) -> Result<BTreeMap<String, String>> {
    let staged: std::collections::BTreeMap<&str, Vec<u8>> = pending
        .edits
        .iter()
        .map(|edit| {
            Ok((
                edit.surface.as_str(),
                edit.contents.to_bytes().map_err(anyhow::Error::msg)?,
            ))
        })
        .collect::<Result<_>>()?;
    let mut before_images = std::collections::BTreeMap::new();
    for before in &applying.before_images {
        if before_images
            .insert(before.target.as_str(), before.contents.as_ref())
            .is_some()
        {
            anyhow::bail!("duplicate before image for {}", before.target);
        }
    }
    if before_images.keys().copied().collect::<Vec<_>>()
        != staged.keys().copied().collect::<Vec<_>>()
    {
        anyhow::bail!("proposal before images do not match staged targets");
    }
    let resolved_surfaces = proposal_expected_resolved_surfaces(applying, decisions)?;
    if resolved_surfaces
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>()
        != staged.keys().copied().collect::<Vec<_>>()
    {
        anyhow::bail!("live Ward decisions do not match staged targets");
    }
    for before in &applying.before_images {
        let expected_resolved = resolved_surfaces
            .get(before.target.as_str())
            .with_context(|| format!("missing Ward decision for {}", before.target))?;
        let current = crate::threads_gate::read_surface_if_exists(workspace, expected_resolved)?;
        let before_bytes = before
            .contents
            .as_ref()
            .map(|contents| contents.to_bytes().map_err(anyhow::Error::msg))
            .transpose()?;
        let after_bytes = staged
            .get(before.target.as_str())
            .with_context(|| format!("missing staged contents for {}", before.target))?;
        if current != before_bytes && current.as_deref() != Some(after_bytes.as_slice()) {
            anyhow::bail!(
                "surface {} diverged from both before and staged contents during recovery",
                before.target
            );
        }
    }
    Ok(resolved_surfaces)
}

struct ProposalTerminalAudit {
    replacement: Option<ProposalReplacementIntent>,
    event_type: String,
    files_touched: Vec<String>,
    window_close: Option<coven_threads_core::ProposalWindowCloseAuditDetail>,
}

struct ProposalWindowContext {
    familiar_id: String,
    weave_hash: Vec<u8>,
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

fn terminal_decision_label(terminal: &ProposalTerminalAudit) -> &'static str {
    match terminal.event_type.as_str() {
        // Outcome unknown, may have been written: never "approved" or
        // "rejected" (coven-threads#144). Its label is the Threads close reason.
        event if event == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag() => {
            coven_threads_core::WindowCloseReason::RecoveryUnresolved.tag()
        }
        "proposal_approved" => "approved",
        "proposal_vetoed" => "vetoed",
        "proposal_rejected"
            if terminal.window_close.as_ref().is_some_and(|close| {
                close.reason == coven_threads_core::WindowCloseReason::Superseded
            }) =>
        {
            "superseded"
        }
        _ => "rejected",
    }
}

fn proposal_terminal_event(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<ProposalTerminalAudit>> {
    use rusqlite::OptionalExtension;

    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT event_type, files_touched, detail
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed',
                              '{}')
         ORDER BY id DESC
         LIMIT 1",
                coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()
            ),
            [proposal_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("loading proposal terminal audit event")?;
    row.map(|(event_type, files_touched, detail)| {
        Ok(ProposalTerminalAudit {
            replacement: if event_type == "proposal_rejected" {
                let detail: Option<Value> =
                    detail.as_deref().map(serde_json::from_str).transpose()?;
                match detail.as_ref().map(|d| {
                    (
                        d.get("replacementProposalId"),
                        d.get("replacementProposalRevision"),
                    )
                }) {
                    Some((Some(id), Some(revision))) => Some(ProposalReplacementIntent {
                        proposal_id: serde_json::from_value(id.clone())?,
                        proposal_revision: serde_json::from_value(revision.clone())?,
                    }),
                    None | Some((None, None)) => None,
                    _ => anyhow::bail!("incomplete terminal replacement identity"),
                }
            } else {
                None
            },
            window_close: if event_type
                == coven_threads_core::AuditEventType::ProposalRejected.tag()
            {
                detail
                    .map(|detail| {
                        serde_json::from_str(&detail)
                            .context("terminal audit close detail is invalid")
                    })
                    .transpose()?
            } else if event_type
                == coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()
            {
                // Outcome unknown: no replay, the owner's rationale is kept.
                let detail = detail.context("outcome-unresolved close has no detail")?;
                let close: coven_threads_core::OwnerAttestedCloseAuditDetail =
                    serde_json::from_str(&detail)
                        .context("outcome-unresolved close detail is invalid")?;
                Some(coven_threads_core::ProposalWindowCloseAuditDetail {
                    reason: close.reason,
                    replay_hash_matched: close.replay_hash_matched,
                    rationale: Some(close.rationale),
                })
            } else {
                None
            },
            event_type,
            files_touched: serde_json::from_str(&files_touched)
                .context("terminal audit files_touched is invalid")?,
        })
    })
    .transpose()
}

fn proposal_surface_scope(
    pending: &coven_threads_core::PendingProposal,
) -> Option<std::collections::BTreeSet<String>> {
    let mut scope = BTreeSet::new();
    for edit in &pending.edits {
        if !scope.insert(edit.surface.as_str().to_string()) {
            return None;
        }
    }
    Some(scope)
}

fn proposal_authority_signature(
    document: &ProposalEnvelopeDocument,
    review_kind: PendingReviewKind,
) -> Result<String> {
    let mut signature = json!({
        "reviewKind": review_kind.as_str(),
        "scheduled": document.scheduled().is_some(),
    });
    if let Some(scheduled) = document.scheduled() {
        let mut affected_regions = BTreeSet::new();
        for region in &scheduled.classification().affected_regions {
            anyhow::ensure!(
                affected_regions.insert(region.as_str().to_string()),
                "proposal classification has duplicate affected regions"
            );
        }
        signature["pathTierFloor"] = json!(scheduled.classification().path_tier_floor);
        signature["approvalPath"] = serde_json::to_value(&scheduled.classification().approval_path)
            .context("serializing proposal approval path")?;
        signature["affectedRegions"] = json!(affected_regions.into_iter().collect::<Vec<_>>());
    }
    serde_json::to_string(&signature).context("serializing proposal authority signature")
}

enum ReplacementProposalCandidate {
    Missing,
    Claimed,
    Pending(PathBuf),
    Ambiguous,
}

fn replacement_proposal_candidate(
    coven_home: &Path,
    proposal_id: Uuid,
) -> Result<ReplacementProposalCandidate> {
    let pending_dir = coven_home.join("pending");
    let entries = match fs::read_dir(&pending_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ReplacementProposalCandidate::Missing);
        }
        Err(err) => return Err(err).with_context(|| format!("reading {}", pending_dir.display())),
    };
    let pending_suffix = format!("-{proposal_id}.json");
    let exact_pending = format!("{proposal_id}.json");
    let approve_suffix = format!("{pending_suffix}.approve.deciding");
    let exact_approve = format!("{proposal_id}.json.approve.deciding");
    let reject_suffix = format!("{pending_suffix}.reject.deciding");
    let exact_reject = format!("{proposal_id}.json.reject.deciding");
    let mut pending = None;
    let mut claimed = 0_u8;
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !crate::proposal_store::is_active_proposal_file(name) {
            continue;
        }
        if name == exact_pending || name.ends_with(&pending_suffix) {
            if pending.replace(path).is_some() {
                return Ok(ReplacementProposalCandidate::Ambiguous);
            }
            continue;
        }
        if name == exact_approve
            || name.ends_with(&approve_suffix)
            || name == exact_reject
            || name.ends_with(&reject_suffix)
        {
            claimed = claimed.saturating_add(1);
            if claimed > 1 {
                return Ok(ReplacementProposalCandidate::Ambiguous);
            }
        }
    }
    Ok(match (pending, claimed) {
        (Some(path), 0) => ReplacementProposalCandidate::Pending(path),
        (None, 0) => ReplacementProposalCandidate::Missing,
        (None, 1) => ReplacementProposalCandidate::Claimed,
        _ => ReplacementProposalCandidate::Ambiguous,
    })
}

fn validate_superseding_replacement(
    coven_home: &Path,
    conn: &rusqlite::Connection,
    current: &ProposalEnvelopeDocument,
    current_review_kind: PendingReviewKind,
    replacement: &ProposalReplacementIntent,
    restored_window: Option<(time::OffsetDateTime, time::OffsetDateTime)>,
) -> std::result::Result<(), &'static str> {
    if replacement.proposal_id == current.pending().id.0 {
        return Err("proposal-replacement-self-reference");
    }
    let replacement_terminal = proposal_terminal_event(conn, &replacement.proposal_id.to_string())
        .map_err(|_| "proposal-replacement-ambiguous")?;
    let replacement_path = match replacement_proposal_candidate(coven_home, replacement.proposal_id)
        .map_err(|_| "proposal-replacement-ambiguous")?
    {
        ReplacementProposalCandidate::Missing => {
            return Err(if replacement_terminal.is_some() {
                "proposal-replacement-already-decided"
            } else {
                "proposal-replacement-not-found"
            });
        }
        ReplacementProposalCandidate::Claimed => {
            return Err(if replacement_terminal.is_some() {
                "proposal-replacement-ambiguous"
            } else {
                "proposal-replacement-decision-in-progress"
            });
        }
        ReplacementProposalCandidate::Pending(path) => {
            if replacement_terminal.is_some() {
                return Err("proposal-replacement-ambiguous");
            }
            path
        }
        ReplacementProposalCandidate::Ambiguous => return Err("proposal-replacement-ambiguous"),
    };
    let replacement_document = read_pending_proposal_document(&replacement_path)
        .map_err(|_| "proposal-replacement-ambiguous")?;
    if replacement_document.decision_request.is_some()
        || replacement_document.decision_state.is_some()
    {
        return Err("proposal-replacement-decision-in-progress");
    }
    if replacement_document
        .revision()
        .map_err(|_| "proposal-replacement-ambiguous")?
        != replacement.proposal_revision
    {
        return Err("proposal-replacement-revision-mismatch");
    }
    let replacement_staged_at = replacement_document.pending().staged_at;
    if let Some((original_deadline, claimed_at)) = restored_window {
        let id = replacement.proposal_id.to_string();
        if replacement_staged_at < original_deadline
            || replacement_document
                .scheduled()
                .and_then(|s| s.veto_deadline())
                .is_none_or(|end| end <= claimed_at)
            || !proposal_window_opened(conn, &id).map_err(|_| "proposal-replacement-ambiguous")?
            || window_recovery::visibility_interrupted(conn, &id)
                .map_err(|_| "proposal-replacement-ambiguous")?
            || !matches!(
                validate_proposal_submission_document(coven_home, conn, &replacement_document),
                Ok(ScheduledSubmissionValidation::Verified)
            )
        {
            return Err("proposal-replacement-fresh-window-required");
        }
        if window_recovery::deadline_replay_matches(coven_home, conn, current, claimed_at)
            .map_err(|_| "proposal-replacement-replay-unavailable")?
            != Some(true)
        {
            return Err("proposal-replacement-replay-unavailable");
        }
    }
    let current_staged_at = current.pending().staged_at;
    if replacement_staged_at == current_staged_at {
        return Err("proposal-replacement-ambiguous");
    }
    if replacement_staged_at < current_staged_at {
        return Err("proposal-replacement-not-newer");
    }
    let replacement_review_kind =
        PendingReviewKind::from_stored_value(replacement_document.review_kind.as_deref())
            .ok_or("proposal-replacement-ambiguous")?;
    let current_pending = current.pending();
    let replacement_pending = replacement_document.pending();
    let current_scope =
        proposal_surface_scope(current_pending).ok_or("proposal-replacement-ambiguous")?;
    let replacement_scope =
        proposal_surface_scope(replacement_pending).ok_or("proposal-replacement-ambiguous")?;
    if current_pending.familiar_id != replacement_pending.familiar_id
        || current_pending.writer != replacement_pending.writer
        || current_pending.channel != replacement_pending.channel
        || current_review_kind != replacement_review_kind
        || current_scope != replacement_scope
        || proposal_authority_signature(current, current_review_kind)
            .map_err(|_| "proposal-replacement-ambiguous")?
            != proposal_authority_signature(&replacement_document, replacement_review_kind)
                .map_err(|_| "proposal-replacement-ambiguous")?
    {
        return Err("proposal-replacement-mismatch");
    }
    Ok(())
}

fn proposal_window_opened(conn: &rusqlite::Connection, proposal_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
             SELECT 1
             FROM ward_audit
             WHERE proposal_id = ?1
               AND event_type = 'proposal_window_opened'
         )",
        [proposal_id],
        |row| row.get(0),
    )
    .context("checking proposal window audit state")
}

fn proposal_window_context(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<ProposalWindowContext>> {
    use rusqlite::OptionalExtension;

    conn.query_row(
        "SELECT familiar_id, ward_hash
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type = 'proposal_window_opened'
         ORDER BY id DESC
         LIMIT 1",
        [proposal_id],
        |row| {
            Ok(ProposalWindowContext {
                familiar_id: row.get(0)?,
                weave_hash: row.get(1)?,
            })
        },
    )
    .optional()
    .context("loading proposal window audit context")
}

fn proposal_window_opened_weave_hash(
    conn: &rusqlite::Connection,
    proposal_id: &str,
) -> Result<Option<Vec<u8>>> {
    use rusqlite::OptionalExtension;

    conn.query_row(
        "SELECT ward_hash
         FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type = 'proposal_window_opened'
         ORDER BY id DESC
         LIMIT 1",
        [proposal_id],
        |row| row.get(0),
    )
    .optional()
    .context("loading proposal window weave hash")
}

fn revalidation_failure_weave_hash(
    coven_home: &Path,
    proposal_id: &str,
    state: Result<crate::threads_gate::WeaveState>,
    opened: Option<&ProposalWindowContext>,
) -> Result<Vec<u8>> {
    match state {
        Ok(state) => Ok(state.weave.weave_hash().to_vec()),
        Err(error) => {
            let Some(opened) = opened else {
                return Err(error);
            };
            crate::daemon::append_daemon_recovery_log(
                coven_home,
                &format!(
                    "threads proposal {proposal_id}: rejection replay failed: {error:#}; \
                     closing against committed window evidence with replay_hash_matched=false"
                ),
            );
            Ok(opened.weave_hash.clone())
        }
    }
}

fn append_open_window_revalidation_failure(
    conn: &rusqlite::Connection,
    pending: &coven_threads_core::PendingProposal,
    opened: &ProposalWindowContext,
    approval_path_label: &str,
    approver: Option<&coven_threads_core::WriterId>,
    rationale: Option<&str>,
    now: time::OffsetDateTime,
) -> Result<()> {
    let proposal_id = pending.id.0.to_string();
    let files_touched: Vec<String> = pending
        .edits
        .iter()
        .map(|edit| edit.surface.as_str().to_string())
        .collect();
    let window_close = coven_threads_core::ProposalWindowCloseAuditDetail {
        reason: coven_threads_core::WindowCloseReason::RevalidationFailed,
        replay_hash_matched: Some(false),
        rationale: rationale.map(str::to_string),
    };
    append_proposal_decision_audit(
        conn,
        ProposalDecisionAudit {
            event_type: coven_threads_core::AuditEventType::ProposalRejected,
            proposal_id: &proposal_id,
            familiar_id: &opened.familiar_id,
            weave_hash: &opened.weave_hash,
            approver,
            files_touched: &files_touched,
            decision: coven_threads_core::WindowCloseReason::RevalidationFailed.tag(),
            approval_rationale: rationale,
            approval_path_label,
            window_close: Some(&window_close),
            channel: pending.channel,
        },
        now,
    )
}

fn find_any_pending_decision_claim(
    coven_home: &Path,
    proposal_id: &str,
) -> Option<(PathBuf, String)> {
    let pending_dir = coven_home.join("pending");
    let entries = fs::read_dir(pending_dir).ok()?;
    let marker = format!("-{proposal_id}.json.");
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some((_, suffix)) = name.split_once(&marker) else {
            continue;
        };
        let Some(decision) = suffix.strip_suffix(".deciding").map(str::to_string) else {
            continue;
        };
        if matches!(decision.as_str(), "approve" | "reject") {
            return Some((path, decision));
        }
    }
    None
}

#[cfg(test)]
fn find_pending_decision_claim(
    coven_home: &Path,
    proposal_id: &str,
    decision: &str,
) -> Option<PathBuf> {
    find_any_pending_decision_claim(coven_home, proposal_id)
        .filter(|(_, claimed_decision)| claimed_decision == decision)
        .map(|(path, _)| path)
}

fn cleanup_terminal_proposal_artifacts(coven_home: &Path, proposal_id: Uuid) -> Result<()> {
    if let Some((claim, _)) = find_any_pending_decision_claim(coven_home, &proposal_id.to_string())
    {
        crate::proposal_store::remove_existing(&claim)
            .with_context(|| format!("removing terminal proposal claim {}", claim.display()))?;
    }
    if let Some(pending) = find_pending_proposal(coven_home, proposal_id)? {
        crate::proposal_store::remove_existing(&pending).with_context(|| {
            format!(
                "removing terminal proposal pending file {}",
                pending.display()
            )
        })?;
    }
    Ok(())
}

fn human_familiar_id_for_weave(
    coven_home: &Path,
    familiar_uuid: coven_threads_core::FamiliarId,
) -> Result<Option<String>> {
    for familiar in crate::cockpit_sources::read_familiars(coven_home)? {
        if crate::threads_gate::familiar_weave_id(&familiar.id) == familiar_uuid {
            return Ok(Some(familiar.id));
        }
    }
    Ok(None)
}

fn authorization_from_writer(writer: &coven_threads_core::WriterId) -> ward::Authorization {
    writer
        .as_str()
        .strip_prefix("principal:")
        .map(|fp| ward::Authorization::signed_by(fp.to_string()))
        .unwrap_or_else(ward::Authorization::unsigned)
}

#[cfg(test)]
type WardConfigCheckHook = std::sync::Mutex<BTreeMap<PathBuf, Vec<u8>>>;

#[cfg(test)]
fn ward_config_check_hook() -> &'static WardConfigCheckHook {
    static HOOK: std::sync::OnceLock<WardConfigCheckHook> = std::sync::OnceLock::new();
    HOOK.get_or_init(|| std::sync::Mutex::new(BTreeMap::new()))
}

#[cfg(test)]
fn set_ward_config_check_hook(path: &Path, replacement: Vec<u8>) {
    ward_config_check_hook()
        .lock()
        .expect("Ward config check hook lock poisoned")
        .insert(path.to_path_buf(), replacement);
}

#[cfg(test)]
fn maybe_run_ward_config_check_hook(workspace: &Path) -> Result<()> {
    let path = workspace.join(ward::WARD_CONFIG_FILE);
    let replacement = ward_config_check_hook()
        .lock()
        .map_err(|_| anyhow::anyhow!("Ward config check hook lock poisoned"))?
        .remove(&path);
    if let Some(replacement) = replacement {
        std::fs::write(&path, replacement)
            .with_context(|| format!("running Ward config check hook for {}", path.display()))?;
    }
    Ok(())
}

#[cfg(not(test))]
fn maybe_run_ward_config_check_hook(_workspace: &Path) -> Result<()> {
    Ok(())
}

fn ward_config_is_unchanged(workspace: &Path, expected: &ward::WardConfig) -> Result<bool> {
    maybe_run_ward_config_check_hook(workspace)?;
    Ok(ward::WardConfig::load(workspace)?.as_ref() == Some(expected))
}

fn staged_edits_to_ward_edits(
    pending: &coven_threads_core::PendingProposal,
) -> Result<Vec<ward::FileEdit>> {
    pending
        .edits
        .iter()
        .map(|edit| {
            let bytes = edit
                .contents
                .to_bytes()
                .map_err(|err| anyhow::anyhow!("decoding staged contents: {err}"))?;
            let contents = String::from_utf8(bytes)
                .context("staged proposal contents are not utf8; Ward FileEdit is text-only")?;
            Ok(ward::FileEdit::new(edit.surface.as_str(), contents))
        })
        .collect()
}

// Refusal evidence shares the decision's clock without copying its borrowed inputs.
#[allow(clippy::too_many_arguments)]
fn append_proposal_refusal_audit(
    conn: &rusqlite::Connection,
    proposal_id: &str,
    familiar_id: &str,
    weave_hash: &[u8],
    approver: Option<&coven_threads_core::WriterId>,
    files_touched: &[String],
    channel: coven_threads_core::Channel,
    now: time::OffsetDateTime,
) -> Result<()> {
    append_proposal_decision_audit(
        conn,
        ProposalDecisionAudit {
            event_type: coven_threads_core::AuditEventType::ValidationVerdict,
            proposal_id,
            familiar_id,
            weave_hash,
            approver,
            files_touched,
            decision: "proposal-revalidation-failed",
            approval_rationale: None,
            approval_path_label: "human_review",
            window_close: None,
            channel,
        },
        now,
    )
}

struct ProposalDecisionAudit<'a> {
    event_type: coven_threads_core::AuditEventType,
    proposal_id: &'a str,
    familiar_id: &'a str,
    weave_hash: &'a [u8],
    approver: Option<&'a coven_threads_core::WriterId>,
    files_touched: &'a [String],
    decision: &'a str,
    approval_rationale: Option<&'a str>,
    approval_path_label: &'a str,
    window_close: Option<&'a coven_threads_core::ProposalWindowCloseAuditDetail>,
    channel: coven_threads_core::Channel,
}

struct ApprovedProposalFinalization<'a> {
    proposal_id: &'a str,
    familiar_id: &'a str,
    workspace: &'a Path,
    weave_hash: &'a [u8],
    approver: Option<&'a coven_threads_core::WriterId>,
    apply_report: &'a ward::ApplyReport,
    gated_targets: &'a [String],
    approved_bytes: &'a BTreeMap<String, Vec<u8>>,
    files_touched: &'a [String],
    rationale: Option<&'a str>,
    approval_path_label: &'a str,
    window_close: Option<&'a coven_threads_core::ProposalWindowCloseAuditDetail>,
    channel: coven_threads_core::Channel,
    probe_summary: Option<&'a crate::ward_probes::ProbeSummary>,
    decided_at: time::OffsetDateTime,
}

fn finalize_approved_proposal(
    conn: &rusqlite::Connection,
    finalization: ApprovedProposalFinalization<'_>,
) -> Result<()> {
    store::durable_transaction(conn, || {
        crate::threads_gate::append_apply_audit_records_at(
            conn,
            Some(finalization.proposal_id),
            finalization.familiar_id,
            finalization.weave_hash,
            finalization.apply_report,
            finalization.channel,
            finalization.decided_at,
        )?;
        for target in finalization.gated_targets {
            let expected_bytes = finalization
                .approved_bytes
                .get(target)
                .with_context(|| format!("approved target {target} is missing staged contents"))?;
            crate::threads_gate::advance_surface_baseline_from_bytes(
                conn,
                finalization.familiar_id,
                finalization.workspace,
                target,
                expected_bytes,
            )?;
        }
        append_proposal_decision_audit_with_evidence(
            conn,
            ProposalDecisionAudit {
                event_type: coven_threads_core::AuditEventType::ProposalApproved,
                proposal_id: finalization.proposal_id,
                familiar_id: finalization.familiar_id,
                weave_hash: finalization.weave_hash,
                approver: finalization.approver,
                files_touched: finalization.files_touched,
                decision: "approved",
                approval_rationale: finalization.rationale,
                approval_path_label: finalization.approval_path_label,
                window_close: finalization.window_close,
                channel: finalization.channel,
            },
            finalization.probe_summary,
            None,
            finalization.decided_at,
        )?;
        Ok(())
    })
}

fn append_proposal_decision_audit(
    conn: &rusqlite::Connection,
    audit: ProposalDecisionAudit<'_>,
    now: time::OffsetDateTime,
) -> Result<()> {
    append_proposal_decision_audit_with_evidence(conn, audit, None, None, now)
}

fn append_proposal_decision_audit_with_evidence(
    conn: &rusqlite::Connection,
    audit: ProposalDecisionAudit<'_>,
    probe_summary: Option<&crate::ward_probes::ProbeSummary>,
    replacement: Option<&ProposalReplacementIntent>,
    now: time::OffsetDateTime,
) -> Result<()> {
    anyhow::ensure!(
        audit.event_type != coven_threads_core::AuditEventType::ProposalOutcomeUnresolved,
        "only the owner command writes an outcome-unknown close"
    );
    let terminal = matches!(
        audit.event_type,
        coven_threads_core::AuditEventType::ProposalApproved
            | coven_threads_core::AuditEventType::ProposalRejected
            | coven_threads_core::AuditEventType::ProposalVetoed
    );
    if terminal {
        anyhow::ensure!(
            proposal_terminal_event(conn, audit.proposal_id)?.is_none(),
            "proposal already has a terminal audit event"
        );
        let opened = proposal_window_opened(conn, audit.proposal_id)?;
        anyhow::ensure!(
            opened == audit.window_close.is_some(),
            if opened {
                "opened proposal window requires typed terminal close evidence"
            } else {
                "human proposal path must not fabricate window close evidence"
            }
        );
    }
    let files_touched = serde_json::to_string(audit.files_touched)?;
    let detail = match audit.event_type {
        coven_threads_core::AuditEventType::ProposalApproved => {
            let mut detail =
                serde_json::to_value(&coven_threads_core::ProposalApprovalAuditDetail {
                    approval_path_label: audit.approval_path_label.to_string(),
                    rationale: audit.approval_rationale.map(str::to_string),
                    window_close: audit.window_close.cloned(),
                })?;
            if let Some(probe_summary) = probe_summary {
                detail
                    .as_object_mut()
                    .expect("proposal approval detail is an object")
                    .insert("probeSummary".to_string(), json!(probe_summary));
            }
            if audit
                .approver
                .is_some_and(|actor| actor.as_str() == HISTORICAL_UNKNOWN_DECISION_ACTOR)
            {
                detail
                    .as_object_mut()
                    .expect("proposal approval detail is an object")
                    .insert(
                        "decisionOrigin".to_string(),
                        json!({"kind": "historical_unknown"}),
                    );
            }
            Some(serde_json::to_string(&detail)?)
        }
        coven_threads_core::AuditEventType::ProposalRejected
        | coven_threads_core::AuditEventType::ProposalVetoed => {
            let mut detail = audit.window_close.map(serde_json::to_value).transpose()?;
            if let (Some(detail), Some(replacement)) = (&mut detail, replacement) {
                detail["replacementProposalId"] = json!(replacement.proposal_id);
                detail["replacementProposalRevision"] = json!(replacement.proposal_revision);
            }
            detail.map(|value| value.to_string())
        }
        _ => None,
    };
    let now = now.format(&time::format_description::well_known::Rfc3339)?;
    let write = || {
        conn.execute(
            "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_version, ward_hash,
            tier, decision, approver, diff_hash, detail, files_touched,
            channel, thread_id, submitted_at, decided_at
        ) VALUES (?1, ?2, ?3, NULL, ?4, NULL, ?5, ?6, NULL, ?7, ?8, ?9, NULL, ?10, ?10)",
            rusqlite::params![
                audit.event_type.tag(),
                audit.proposal_id,
                audit.familiar_id,
                audit.weave_hash,
                audit.decision,
                audit.approver.map(|w| w.as_str().to_string()),
                detail,
                files_touched,
                format!("{:?}", audit.channel).to_lowercase(),
                now,
            ],
        )
        .context("appending proposal decision to ward_audit")?;
        if terminal {
            conn.execute(
                "DELETE FROM coven_window_replay WHERE proposal_id=?1",
                [audit.proposal_id],
            )?;
        }
        Ok(())
    };
    if terminal {
        store::durable_transaction(conn, write)
    } else {
        write()
    }
}

/// Serialize one Ward per-edit outcome for the `/familiars/{id}/edits` response.
fn ward_change_json(change: &crate::ward::AppliedChange) -> Value {
    use crate::ward::{Disposition, Verdict};

    let disposition = match change.disposition {
        Disposition::Applied => "applied",
        Disposition::HeldForCoherence => "held",
        Disposition::Refused => "refused",
    };
    let verdict = match &change.decision.verdict {
        Verdict::Allow => json!({ "kind": "allow" }),
        Verdict::AllowWithLog => json!({ "kind": "allowWithLog" }),
        Verdict::RequiresCoherenceReview => json!({ "kind": "requiresCoherenceReview" }),
        Verdict::AuthorizedProtectedChange => json!({ "kind": "authorizedProtectedChange" }),
        Verdict::Blocked { reason } => {
            json!({ "kind": "blocked", "reason": reason.to_string() })
        }
    };
    let mut value = json!({
        "target": change.decision.target,
        "resolved": change.decision.resolved,
        "tier": u8::from(change.decision.tier),
        "verdict": verdict,
        "disposition": disposition,
    });
    if let Some(audit) = &change.audit {
        value["audit"] = serde_json::to_value(audit).unwrap_or(Value::Null);
    }
    value
}

// ---- AFS routes ---------------------------------------------------------
//
// `afs.session.*`, `afs.timeline`, and `afs.mount` from
// `specs/coven-agent-fs/DESIGN.md` section 3.2, mapped onto the daemon's REST
// idiom. Same-user local IPC only: like session handoff, these must never be
// proxied to a remote listener.

fn afs_failure(error: crate::afs::AfsError) -> Result<ApiResponse> {
    let (status, code, message) = error.parts();
    api_error(status, code, &message, None)
}

/// Split `/afs/sessions/<id>[/<action>]`.
fn afs_target(path: &str) -> Option<(String, Option<String>)> {
    let rest = path.strip_prefix("/afs/sessions/")?;
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        Some((id, action)) if !id.is_empty() && !action.is_empty() => {
            Some((id.to_string(), Some(action.to_string())))
        }
        Some(_) => None,
        None => Some((rest.to_string(), None)),
    }
}

fn afs_create(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return api_error(400, "invalid_request", "Malformed request body.", None),
    };
    let request: crate::afs::CreateRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("Invalid AFS session request: {error}"),
                None,
            )
        }
    };
    if request.project_root.trim().is_empty() {
        return api_error(400, "invalid_request", "projectRoot is required.", None);
    }
    match crate::afs::AfsStore::new(coven_home).create(&request) {
        Ok(view) => json_response(201, &view),
        Err(error) => afs_failure(error),
    }
}

fn afs_list(coven_home: &Path) -> Result<ApiResponse> {
    match crate::afs::AfsStore::new(coven_home).list() {
        Ok(sessions) => json_response(200, &json!({ "sessions": sessions })),
        Err(error) => afs_failure(error),
    }
}

fn afs_read(coven_home: &Path, path: &str, query: Option<&str>) -> Result<ApiResponse> {
    let Some((id, action)) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let store = crate::afs::AfsStore::new(coven_home);
    match action.as_deref() {
        None => match store.get(&id) {
            Ok(view) => json_response(200, &view),
            Err(error) => afs_failure(error),
        },
        Some("diff") => match query.and_then(|q| decoded_query_param(q, "path")) {
            Some(path) => match store.file_diff(&id, &path) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            },
            None => match store.diff(&id) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            },
        },
        Some("timeline") => {
            let since = query
                .and_then(|q| query_param(q, "since"))
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let limit = match query
                .and_then(|q| query_param(q, "limit"))
                .map(|value| value.parse::<usize>())
            {
                Some(Ok(limit)) if (1..=1000).contains(&limit) => limit,
                Some(_) => {
                    return api_error(
                        400,
                        "invalid_request",
                        "limit must be between 1 and 1000.",
                        None,
                    )
                }
                None => 100,
            };
            match store.timeline(&id, since, limit) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        Some(_) => api_error(404, "not_found", "Route not found.", None),
    }
}

fn afs_write(coven_home: &Path, path: &str, body: Option<&str>) -> Result<ApiResponse> {
    let Some((id, Some(action))) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return api_error(400, "invalid_request", "Malformed request body.", None),
    };
    let store = crate::afs::AfsStore::new(coven_home);
    match action.as_str() {
        "join" => {
            let actor = coven_afs::Actor {
                afs_session_id: Some(id.clone()),
                coven_session_id: payload
                    .get("sessionId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                familiar_id: payload
                    .get("familiarId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                issue_ref: payload
                    .get("issueRef")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                turn: payload.get("turn").and_then(|value| value.as_i64()),
                tool_call_id: None,
            };
            match store.join(&id, &actor) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        "discard" => {
            let confirm = payload
                .get("confirm")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let retain_audit = payload
                .get("retainAudit")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            match store.discard(&id, confirm, retain_audit) {
                Ok(()) => json_response(200, &json!({ "id": id, "discarded": true })),
                Err(error) => afs_failure(error),
            }
        }
        "commit" => {
            let request: crate::afs::CommitRequest = match serde_json::from_value(payload) {
                Ok(request) => request,
                Err(error) => {
                    return api_error(
                        400,
                        "invalid_request",
                        &format!("Invalid AFS commit request: {error}"),
                        None,
                    )
                }
            };
            // A dry run answers "would this commit land, and if not why" with
            // no side effects at all, so a client can preview before asking an
            // operator to confirm.
            if request.dry_run {
                return match store.commit_dry_run(&id, &request) {
                    Ok(view) => json_response(200, &view),
                    Err(error) => afs_failure(error),
                };
            }
            match store.commit(&id, &request) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        "mount" => match store.mount(&id) {
            Ok(view) => json_response(200, &view),
            Err(error) => afs_failure(error),
        },
        _ => api_error(404, "not_found", "Route not found.", None),
    }
}

/// `DELETE /afs/sessions/:id/mount` — unmount.
///
/// Only `mount` accepts DELETE. `discard` is a POST even though it destroys a
/// delta (DESIGN.md §3.2), so there is no other destructive verb to route here.
fn afs_delete(coven_home: &Path, path: &str) -> Result<ApiResponse> {
    let Some((id, Some(action))) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    if action != "mount" {
        return api_error(404, "not_found", "Route not found.", None);
    }
    let store = crate::afs::AfsStore::new(coven_home);
    match store.unmount(&id) {
        Ok(was_mounted) => json_response(
            200,
            &json!({ "id": id, "mounted": false, "unmounted": was_mounted }),
        ),
        Err(error) => afs_failure(error),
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

#[cfg(feature = "threads-test-clock")]
fn deterministic_threads_clock_response(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let request: DeterministicThreadsClockRequest =
        match serde_json::from_str(body.unwrap_or_default()) {
            Ok(request) => request,
            Err(error) => {
                return api_error(
                    400,
                    "invalid_request",
                    &format!("Deterministic Threads clock request is invalid: {error}"),
                    None,
                );
            }
        };
    match crate::threads_clock::set_now(coven_home, &request.capability, request.now) {
        Ok(snapshot) => json_response(
            200,
            &json!({
                "ok": true,
                "now": snapshot.now.format(&time::format_description::well_known::Rfc3339)?,
                "source": snapshot.source.as_str(),
            }),
        ),
        Err(error) => map_deterministic_threads_clock_error(error),
    }
}

/// Owner-IPC control of the synthetic Ward power-loss fixture (#1640).
#[cfg(feature = "threads-test-clock")]
fn ward_power_loss_fixture_response(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    use crate::ward_power_loss_fixture as fixture;
    let request: fixture::ControlRequest = match serde_json::from_str(body.unwrap_or_default()) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("Synthetic Ward power-loss request is invalid: {error}"),
                None,
            );
        }
    };
    match fixture::control(coven_home, &request) {
        Ok(report) => json_response(200, &json!({ "ok": true, "report": report })),
        Err(error) if error.is::<fixture::InactiveFixture>() => api_error(
            409,
            "ward_power_loss_fixture_inactive",
            "The synthetic Ward power-loss fixture is not active for this daemon.",
            None,
        ),
        Err(error) if error.is::<fixture::InvalidFixtureCapability>() => api_error(
            403,
            "ward_power_loss_fixture_forbidden",
            "The synthetic Ward power-loss capability was rejected.",
            None,
        ),
        Err(error) if error.is::<fixture::FixtureNotQuiescent>() => api_error(
            503,
            "ward_power_loss_fixture_not_quiescent",
            &format!("{error}"),
            None,
        ),
        Err(error) => api_error(
            500,
            "ward_power_loss_fixture_failed",
            &format!("{error:#}"),
            None,
        ),
    }
}

#[cfg(feature = "threads-test-clock")]
fn deterministic_threads_tick_response(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    let request: DeterministicThreadsTickRequest =
        match serde_json::from_str(body.unwrap_or_default()) {
            Ok(request) => request,
            Err(error) => {
                return api_error(
                    400,
                    "invalid_request",
                    &format!("Deterministic Threads scheduler tick request is invalid: {error}"),
                    None,
                );
            }
        };
    let workers = request.workers.unwrap_or(1);
    if !matches!(workers, 1 | 2) {
        return api_error(
            400,
            "invalid_request",
            "Deterministic Threads ticks support one or two recovery workers.",
            None,
        );
    }
    checkpoint(Phase::TickLockWait);
    let _clock_guard = crate::threads_clock::fixture_control_lock()
        .lock()
        .map_err(|_| anyhow::anyhow!("deterministic Threads clock lock is poisoned"))?;
    checkpoint(Phase::TickLockAcquired);
    match crate::threads_clock::authorize_fixture(coven_home, &request.capability) {
        Ok(snapshot) => {
            checkpoint(Phase::TickAuthorized);
            let worker_results = if workers == 2 {
                std::thread::scope(|scope| -> Result<Vec<usize>> {
                    let first = scope.spawn(|| process_due_threads_proposals(coven_home));
                    let second = scope.spawn(|| process_due_threads_proposals(coven_home));
                    let first = first.join();
                    let second = second.join();
                    Ok(vec![
                        first.map_err(|_| {
                            anyhow::anyhow!("first Threads recovery worker panicked")
                        })??,
                        second.map_err(|_| {
                            anyhow::anyhow!("second Threads recovery worker panicked")
                        })??,
                    ])
                })?
            } else {
                vec![process_due_threads_proposals(coven_home)?]
            };
            checkpoint(Phase::TickWorkersReady);
            let mut body = json!({
                "ok": true,
                "processed": worker_results.iter().sum::<usize>(),
                "now": snapshot.now.format(&time::format_description::well_known::Rfc3339)?,
                "source": snapshot.source.as_str(),
            });
            if workers == 2 {
                body["workerResults"] = json!(worker_results);
            }
            json_response(200, &body)
        }
        Err(error) => map_deterministic_threads_clock_error(error),
    }
}

#[cfg(feature = "threads-test-clock")]
fn map_deterministic_threads_clock_error(error: anyhow::Error) -> Result<ApiResponse> {
    if error
        .downcast_ref::<crate::threads_clock::InactiveFixture>()
        .is_some()
    {
        return api_error(
            404,
            "not_found",
            "Deterministic Threads clock control is inactive for this Coven home.",
            None,
        );
    }
    if error
        .downcast_ref::<crate::threads_clock::InvalidFixtureCapability>()
        .is_some()
    {
        return api_error(
            403,
            "transport_forbidden",
            "Deterministic Threads clock control rejected the supplied fixture capability.",
            Some(json!({ "requiredAuthority": "synthetic_fixture_capability" })),
        );
    }
    if let Some(non_monotonic) =
        error.downcast_ref::<crate::threads_clock::NonMonotonicFixtureTime>()
    {
        return api_error(
            409,
            "threads_test_clock_not_monotonic",
            &non_monotonic.to_string(),
            Some(json!({
                "current": non_monotonic.current.format(&time::format_description::well_known::Rfc3339)?,
                "requested": non_monotonic.requested.format(&time::format_description::well_known::Rfc3339)?,
            })),
        );
    }
    api_error(
        409,
        "threads_test_clock_invalid",
        "Deterministic Threads clock fixture is invalid.",
        Some(json!({ "error": error.to_string() })),
    )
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
