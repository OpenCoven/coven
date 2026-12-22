use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::collections::HashMap;
use std::io::Write;
#[cfg(unix)]
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex, Weak,
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
#[cfg(unix)]
use std::ffi::CString;
use std::io::{BufRead, BufReader, Read};
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::{FileTypeExt, MetadataExt, PermissionsExt},
    net::{UnixListener, UnixStream},
};

use crate::{
    api::{SessionEventBoundaryError, SessionEventBoundaryResult, SessionLaunch, SessionRuntime},
    pty_runner,
};

mod etag_cache;
#[cfg(all(test, unix))]
#[path = "daemon_scoped_launch_tests.rs"]
mod scoped_launch_tests;
mod slots;
mod startup_failure;
mod worker_pool;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonStatus {
    pub pid: u32,
    pub started_at: String,
    pub socket: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_windows_process_creation_time"
    )]
    pub(crate) process_creation_time: Option<WindowsProcessCreationTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowsProcessCreationTime(u64);

impl WindowsProcessCreationTime {
    #[cfg(any(windows, test))]
    fn new(value: u64) -> Result<Self> {
        anyhow::ensure!(value != 0, "invalid Windows process creation time: zero");
        Ok(Self(value))
    }

    #[cfg(any(windows, test))]
    fn get(self) -> u64 {
        self.0
    }
}

impl Serialize for WindowsProcessCreationTime {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for WindowsProcessCreationTime {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        let serialized = value.as_str().ok_or_else(|| {
            serde::de::Error::custom(
                "invalid Windows process creation time: expected a decimal string",
            )
        })?;
        let value = serialized.parse::<u64>().map_err(|_| {
            serde::de::Error::custom(
                "invalid Windows process creation time: expected an unsigned 64-bit decimal string",
            )
        })?;
        if value == 0 {
            return Err(serde::de::Error::custom(
                "invalid Windows process creation time: zero",
            ));
        }
        Ok(Self(value))
    }
}

fn deserialize_optional_windows_process_creation_time<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<WindowsProcessCreationTime>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_null() {
        return Err(serde::de::Error::custom(
            "invalid Windows process creation time: null",
        ));
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

#[derive(Debug)]
struct DaemonStatusParseError {
    source: serde_json::Error,
    process_creation_time_present: bool,
}

impl std::fmt::Display for DaemonStatusParseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "failed to parse daemon status: {}", self.source)
    }
}

impl std::error::Error for DaemonStatusParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonStatusState {
    Running(DaemonStatus),
    Stale(DaemonStatus),
}

#[cfg(any(windows, test))]
#[derive(Debug, Deserialize)]
struct DaemonHealthStatus {
    ok: bool,
    daemon: Option<DaemonStatus>,
}

#[cfg(not(windows))]
const MAX_DAEMON_STATUS_BYTES: usize = coven_client::MAX_DAEMON_STATUS_BYTES;
const DAEMON_LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(2);
// Start and the whole restart share a cold-readiness budget; standalone
// stop/status retain their strict two-second budget.
const DAEMON_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const WINDOWS_STARTUP_HEALTH_PROBE_SLICE: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonSpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub coven_home: PathBuf,
}

pub trait RuntimeKiller: Send {
    fn kill(&mut self) -> Result<()>;

    /// Begin daemon-shutdown cancellation without waiting for this one child.
    /// The default preserves existing PTY behavior; strict piped trees split
    /// signaling from their quiescence proof so N live sessions do not each
    /// consume the daemon's bounded stop budget serially.
    fn signal_shutdown(&mut self) -> Result<()> {
        self.kill()
    }

    fn wait_for_shutdown_quiescence(&mut self, _timeout: Duration) -> Result<()> {
        Ok(())
    }

    /// The Unix process group that holds this session's harness, when the
    /// killer owns one. The liveness sweep probes it to catch a harness that
    /// is gone while its exit observer never reported back (#1196).
    fn process_group(&self) -> Option<u32> {
        None
    }
}

/// Sentinel error returned by `LiveSessionRuntime::send_input` and
/// `kill_session` when the session id isn't in the live registry. The
/// API layer downcasts to this type instead of substring-matching the
/// error message — refactoring the prose now can't accidentally route
/// "not live" cases to the generic 500 path.
#[derive(Debug)]
pub struct NotLiveError {
    pub session_id: String,
}

impl std::fmt::Display for NotLiveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session `{}` is not live in this daemon",
            self.session_id
        )
    }
}

impl std::error::Error for NotLiveError {}

/// Still running and cancellable, but permission covered only the initial prompt.
#[derive(Debug)]
pub(crate) struct EditTurnClosed;
impl std::fmt::Display for EditTurnClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("An approved edit turn cannot accept follow-ups")
    }
}
impl std::error::Error for EditTurnClosed {}

/// Privacy-safe launch disposition: runtime ownership may still be registered
/// after cleanup failed, so callers must preserve an active, killable state.
#[derive(Debug)]
pub(crate) struct RuntimeOwnershipRetainedError;

impl std::fmt::Display for RuntimeOwnershipRetainedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("runtime ownership may remain after launch cleanup")
    }
}

impl std::error::Error for RuntimeOwnershipRetainedError {}

// Only post-spawn prompt delivery has a detached startup observer to drain.
// Ordinary spawn/admission errors must not wait for an observer that cannot run.
#[derive(Debug)]
struct InitialStreamPromptDeliveryFailed;

impl std::fmt::Display for InitialStreamPromptDeliveryFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("initial stream prompt delivery failed")
    }
}

impl std::error::Error for InitialStreamPromptDeliveryFailed {}

type StartupObservation =
    std::result::Result<crate::main_session_start::StartupOutcome, &'static str>;

fn recover_startup_after_launch_error(
    error: anyhow::Error,
    wait: impl FnOnce() -> Option<StartupObservation>,
    poll: impl FnOnce() -> Option<StartupObservation>,
) -> Result<crate::main_session_start::StartupOutcome> {
    // Killing the child does not join the detached stderr/exit observer.
    // Post-spawn delivery failures await its completion within the caller's
    // original startup deadline; pre-spawn/admission errors only poll.
    let observed = if error.is::<InitialStreamPromptDeliveryFailed>() {
        wait()
    } else {
        poll()
    };
    match observed {
        Some(Ok(crate::main_session_start::StartupOutcome::Stale)) => {
            Ok(crate::main_session_start::StartupOutcome::Stale)
        }
        _ => Err(error),
    }
}

#[derive(Default)]
pub struct LiveSessionRuntime {
    registration: crate::store::registration::RegistrationWriter,
    store_pool: crate::store::pool::StorePool,
    host_worker: Option<crate::host_sync::Workers>,
    coven_home: Option<PathBuf>,
    event_writer: Option<crate::event_writer::EventWriter>,
    adoption_resolution: Option<crate::adoption_resolution::ResolutionHealth>,
    sessions: Arc<Mutex<HashMap<String, LiveSessionHandle>>>,
    main_session_starts: Mutex<HashMap<String, Arc<crate::main_session_start::StartupMonitor>>>,
    shutting_down: AtomicBool,
    launch_gate: Arc<LiveLaunchGate>,
    /// Every session this daemon registered, followed by the liveness sweep
    /// until the store settles it (#1196).
    liveness: Mutex<HashMap<String, TrackedRegistration>>,
    /// The harness a test's scoped read launches run, in place of the one
    /// `PATH` resolves.
    #[cfg(all(test, unix))]
    scoped_harness: Option<PathBuf>,
}

/// What a Runtime Authority launch runs under.
enum EnvelopeLaunch {
    /// An envelope whose arguments alone contain the harness: one of
    /// `runtime_envelope::LAUNCHABLE`.
    Args(&'static crate::automations::runtime_envelope::RuntimeEnvelope),
    /// The scoped read envelope, admitted by `trusted_launch::prepare` under
    /// the store gate. It runs in its empty launch folder with exactly its
    /// own environment.
    #[cfg(unix)]
    Scoped(Box<crate::automations::scoped_read::admission::Prepared>),
}

/// One registration the liveness sweep follows. Holding the registration
/// itself, not just the id, keeps a sweep that saw an older registration from
/// settling or releasing a newer one under the same id.
struct TrackedRegistration {
    registration: Arc<LiveSessionRegistration>,
    missing_since: Option<Instant>,
}

/// A registration whose harness stayed missing for the whole grace period.
struct LostSession {
    id: String,
    registration: Arc<LiveSessionRegistration>,
}

#[cfg(test)]
std::thread_local! {
    static LIVE_LAUNCH_DRAIN_WAITS: std::cell::RefCell<Option<std::sync::mpsc::SyncSender<Duration>>> = const { std::cell::RefCell::new(None) };
}

#[derive(Default)]
struct LiveLaunchGate {
    state: Mutex<LiveLaunchGateState>,
    drained: Condvar,
}

#[derive(Default)]
struct LiveLaunchGateState {
    closed: bool,
    next_id: u64,
    in_flight: HashMap<u64, Option<SharedLaunchKiller>>,
}

struct LiveLaunchAdmission {
    gate: Arc<LiveLaunchGate>,
    id: u64,
    active: bool,
}

#[derive(Clone)]
struct SharedLaunchKiller {
    killer: Arc<Mutex<Box<dyn RuntimeKiller>>>,
}

impl RuntimeKiller for SharedLaunchKiller {
    fn kill(&mut self) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.kill(),
            Err(poisoned) => poisoned.into_inner().kill(),
        }
    }

    fn signal_shutdown(&mut self) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.signal_shutdown(),
            Err(poisoned) => poisoned.into_inner().signal_shutdown(),
        }
    }

    fn wait_for_shutdown_quiescence(&mut self, timeout: Duration) -> Result<()> {
        match self.killer.lock() {
            Ok(mut killer) => killer.wait_for_shutdown_quiescence(timeout),
            Err(poisoned) => poisoned.into_inner().wait_for_shutdown_quiescence(timeout),
        }
    }

    fn process_group(&self) -> Option<u32> {
        match self.killer.lock() {
            Ok(killer) => killer.process_group(),
            Err(poisoned) => poisoned.into_inner().process_group(),
        }
    }
}

impl LiveLaunchGate {
    fn begin(self: &Arc<Self>) -> Result<LiveLaunchAdmission> {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        if state.closed {
            return Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ));
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.in_flight.insert(id, None);
        Ok(LiveLaunchAdmission {
            gate: Arc::clone(self),
            id,
            active: true,
        })
    }

    fn close_and_wait(&self) -> Result<()> {
        self.close_and_wait_before(None)
    }

    fn close_and_wait_before(&self, outer_deadline: Option<Instant>) -> Result<()> {
        const ADMISSION_DRAIN_BUDGET: Duration = Duration::from_millis(500);
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.closed = true;
        // A published entry owns an exact tree and is signaled immediately.
        // An unpublished entry never holds this mutex across OS spawn: if its
        // closure resumes, `publish` observes the closed gate and terminates
        // that exact tree before returning it. Piped Unix launches also carry
        // an out-of-process owner-pipe guardian across this pre-publication
        // window; Windows strict launches carry a KILL_ON_JOB_CLOSE handle as
        // soon as their suspended CreateProcess call returns.
        let mut provisional = state
            .in_flight
            .values()
            .filter_map(Clone::clone)
            .collect::<Vec<_>>();
        drop(state);
        let mut failures = Vec::new();
        for killer in &mut provisional {
            if let Err(error) = killer.signal_shutdown() {
                failures.push(format!("{error:#}"));
            }
        }

        let deadline = Instant::now() + ADMISSION_DRAIN_BUDGET;
        let deadline = outer_deadline.map_or(deadline, |outer| outer.min(deadline));
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        while !state.in_flight.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            #[cfg(test)]
            LIVE_LAUNCH_DRAIN_WAITS.with(|slot| {
                if let Some(observer) = slot.borrow().as_ref() {
                    let _ = observer.try_send(remaining);
                }
            });
            let waited = self.drained.wait_timeout(state, remaining);
            state = match waited {
                Ok((state, _)) => state,
                Err(poisoned) => poisoned.into_inner().0,
            };
        }
        anyhow::ensure!(
            failures.is_empty(),
            "failed to terminate {} provisional launch process tree(s): {}",
            failures.len(),
            failures.join("; ")
        );
        Ok(())
    }
}

impl LiveLaunchAdmission {
    fn spawn_owned<T>(
        &self,
        spawn: impl FnOnce(&mut dyn FnMut(Box<dyn RuntimeKiller>) -> Result<()>) -> Result<T>,
    ) -> Result<(T, SharedLaunchKiller)> {
        let mut published = None;
        let mut publish = |killer: Box<dyn RuntimeKiller>| -> Result<()> {
            anyhow::ensure!(
                published.is_none(),
                "live launch killer was published twice"
            );
            let mut shared = SharedLaunchKiller {
                killer: Arc::new(Mutex::new(killer)),
            };
            let mut state = match self.gate.state.lock() {
                Ok(state) => state,
                Err(poisoned) => poisoned.into_inner(),
            };
            let accepted = self.active && !state.closed;
            if accepted {
                let slot = state.in_flight.get_mut(&self.id).ok_or_else(|| {
                    anyhow::anyhow!("live launch admission disappeared before spawn ownership")
                })?;
                *slot = Some(shared.clone());
            }
            drop(state);
            if !accepted {
                let cleanup = shared.signal_shutdown().err();
                return match cleanup {
                    Some(error) => Err(anyhow::anyhow!(
                        "daemon is shutting down; rejected spawned session cleanup failed: {error:#}"
                    )),
                    None => Err(anyhow::anyhow!(
                        "daemon is shutting down; refusing to spawn a new live session"
                    )),
                };
            }
            published = Some(shared);
            Ok(())
        };
        let value = match spawn(&mut publish) {
            Ok(value) => value,
            Err(error) => {
                if let Some(mut killer) = published.take() {
                    let cleanup = killer.signal_shutdown().err();
                    return match cleanup {
                        Some(cleanup) => Err(anyhow::anyhow!(
                            "{error:#}; failed to terminate rejected spawned session: {cleanup:#}"
                        )),
                        None => Err(error),
                    };
                }
                return Err(error);
            }
        };
        let killer = published.context("spawn returned without publishing exact ownership")?;
        Ok((value, killer))
    }

    fn release(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if !self.active {
            return;
        }
        let mut state = match self.gate.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.in_flight.remove(&self.id);
        self.active = false;
        if state.in_flight.is_empty() {
            self.gate.drained.notify_all();
        }
    }
}

impl Drop for LiveLaunchAdmission {
    fn drop(&mut self) {
        self.finish();
    }
}

/// What kind of underlying process is bound to a registered live session.
/// PTY sessions take raw text on stdin (we forward `payload.data` as bytes).
/// Stream sessions take newline-delimited JSON; `payload.data` gets wrapped
/// in a `{"type":"user","message":{"role":"user","content":[{...}]}}` envelope
/// before being written to the child. See `docs/chat-persistence.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveSessionKind {
    Pty,
    Stream,
    EditTurn,
}

/// Registered live session. `input` and `killer` each sit behind their own
/// `Arc<Mutex<…>>` so `send_input` and `kill_session` can drop the global
/// `sessions` map lock before doing any potentially-blocking I/O (a
/// stream-mode harness whose child has stopped reading stdin will block
/// the write; we don't want that to wedge every other session op,
/// including a concurrent `/kill` to recover).
struct LiveSessionHandle {
    kind: LiveSessionKind,
    input: Arc<Mutex<Box<dyn Write + Send>>>,
    killer: Arc<Mutex<Box<dyn RuntimeKiller>>>,
    registration: Arc<LiveSessionRegistration>,
    process_group: Option<u32>,
}

struct LiveSessionRegistration {
    exited: AtomicBool,
    stream_turns: Mutex<crate::stream_turn_state::StreamTurnState>,
    writer: Mutex<Option<crate::maintenance_gate::WriterLease>>,
    event_order: Mutex<()>,
    #[cfg(any(windows, test))]
    pty_drained: std::sync::OnceLock<std::sync::mpsc::Sender<()>>,
    /// A scoped read launch's admitted launch: the attempt's channel and its
    /// launch folder. The registry owns it for the session's life, and it is
    /// finished when the session exits, is killed or is stopped by shutdown.
    #[cfg(unix)]
    scoped: Mutex<Option<crate::automations::scoped_read::admission::Prepared>>,
}

impl LiveSessionRegistration {
    fn new(writer: Option<crate::maintenance_gate::WriterLease>) -> Self {
        Self {
            exited: AtomicBool::new(false),
            stream_turns: Mutex::new(crate::stream_turn_state::StreamTurnState::default()),
            writer: Mutex::new(writer),
            event_order: Mutex::new(()),
            #[cfg(any(windows, test))]
            pty_drained: std::sync::OnceLock::new(),
            #[cfg(unix)]
            scoped: Mutex::new(None),
        }
    }

    #[cfg(unix)]
    fn hold_scoped(&self, prepared: crate::automations::scoped_read::admission::Prepared) {
        *self
            .scoped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(prepared);
    }

    /// Finishes the session's scoped read launch, if it has one: closes the
    /// channel, so every later call is refused, and removes the launch
    /// folder. Each committed operation is already in the store.
    fn finish_scoped(&self) {
        #[cfg(unix)]
        {
            let prepared = self
                .scoped
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(prepared) = prepared {
                prepared.finish();
            }
        }
    }

    fn stream_status_observer(
        self: &Arc<Self>,
        mut startup: Option<pty_runner::PipedStatusObserver>,
    ) -> pty_runner::PipedStatusObserver {
        let registration = Arc::clone(self);
        Box::new(move |source, bytes| {
            if source == pty_runner::PipedOutputSource::Stdout {
                if let Ok(mut turns) = registration.stream_turns.lock() {
                    turns.observe(bytes);
                }
            }
            if let Some(observer) = startup.as_mut() {
                observer(source, bytes);
            }
        })
    }

    fn release_writer(&self) {
        if let Ok(mut writer) = self.writer.lock() {
            drop(writer.take());
        }
    }
}

struct LiveSessionExitCleanup {
    session_id: String,
    sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
    registration: Arc<LiveSessionRegistration>,
}

impl LiveSessionExitCleanup {
    fn mark_exited(&self) {
        self.mark_exited_with_poison_reporter(|| {
            eprintln!(
                "coven daemon: live session registry lock poisoned while reaping a session; recovering cleanup"
            );
        });
    }

    fn mark_exited_with_poison_reporter(&self, report_poisoned: impl FnOnce()) {
        // Publish the exit before touching the registry. If the child wins the
        // race with `register_kind_with_registration`, the registration path
        // sees this flag and drops the newly inserted handle itself.
        self.registration.exited.store(true, Ordering::Release);

        let Some(sessions) = self.sessions.upgrade() else {
            return;
        };
        let (mut sessions, was_poisoned) = match sessions.lock() {
            Ok(sessions) => (sessions, false),
            Err(poisoned) => (poisoned.into_inner(), true),
        };
        let is_current_registration = sessions
            .get(&self.session_id)
            .is_some_and(|handle| Arc::ptr_eq(&handle.registration, &self.registration));
        let removed = if is_current_registration {
            sessions.remove(&self.session_id)
        } else {
            None
        };
        drop(sessions);
        drop(removed);
        self.registration.release_writer();
        self.registration.finish_scoped();
        if was_poisoned {
            report_poisoned();
        }
    }
}

impl LiveSessionRuntime {
    #[cfg(test)]
    pub fn with_coven_home(coven_home: PathBuf) -> Self {
        Self::try_with_coven_home(coven_home)
            .expect("daemon event writer must start for a live session runtime")
    }

    pub fn try_with_coven_home(coven_home: PathBuf) -> Result<Self> {
        let event_writer = crate::event_writer::EventWriter::start(coven_home.clone())?;
        // The ready event writer retains its initialized connection throughout
        // service, including WAL reader state. Health uses only this immutable
        // snapshot; each request still checks durable continuity itself.
        let adoption_resolution = crate::adoption_resolution::store::readiness(&coven_home).ok();
        Ok(Self {
            registration: crate::store::registration::RegistrationWriter::with_turns(
                event_writer.write_turns(),
            ),
            store_pool: Default::default(),
            host_worker: Some(crate::host_sync::Workers::new(&coven_home)),
            coven_home: Some(coven_home),
            event_writer: Some(event_writer),
            adoption_resolution,
            sessions: Arc::default(),
            main_session_starts: Mutex::default(),
            shutting_down: AtomicBool::new(false),
            launch_gate: Arc::default(),
            liveness: Mutex::default(),
            #[cfg(all(test, unix))]
            scoped_harness: None,
        })
    }

    /// Runs scoped read launches with `harness`, for tests.
    #[cfg(all(test, unix))]
    pub(crate) fn with_scoped_harness(mut self, harness: PathBuf) -> Self {
        self.scoped_harness = Some(harness);
        self
    }

    /// The harness executable a scoped read launch runs: admission runs it
    /// with nothing on `PATH` but its own folder, so it must be resolved
    /// here, from the daemon's `PATH`.
    #[cfg(unix)]
    fn scoped_harness_program(&self, harness: &str) -> Result<PathBuf> {
        #[cfg(test)]
        if let Some(program) = &self.scoped_harness {
            return Ok(program.clone());
        }
        let specs = crate::harness::configured_harness_specs()?;
        let spec = specs
            .iter()
            .find(|spec| spec.id == harness)
            .with_context(|| format!("harness `{harness}` is not configured"))?;
        let program = PathBuf::from(crate::harness::spawn_executable_for_platform(
            &spec.executable,
        ));
        if program.is_absolute() {
            return Ok(program);
        }
        std::env::var_os("PATH")
            .and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|folder| folder.join(&program))
                    .find(|candidate| crate::install_conflict::is_runnable(candidate))
            })
            .with_context(|| format!("`{}` is not on PATH", program.display()))
            .context(crate::automations::missions::MissingHarness)
    }

    /// Admits a scoped read launch for `projection` through
    /// `trusted_launch::prepare`, on the daemon's own store connection. Any
    /// refusal fails before anything starts.
    #[cfg(unix)]
    fn prepare_scoped_launch(
        &self,
        launch: &SessionLaunch,
        projection: &crate::automations::authority_projection::AutomationAuthorityConsumerProjection,
    ) -> Result<crate::automations::scoped_read::admission::Prepared> {
        use crate::automations::contract::authority::AuthorityProfileErrorCode;
        let refused = |code, detail: String| {
            anyhow::Error::new(crate::api::RuntimeAuthorityLaunchRefused { code, detail })
        };
        let unavailable =
            |detail| refused(AuthorityProfileErrorCode::TrustedStateUnavailable, detail);
        let coven_home = self
            .coven_home
            .as_deref()
            .ok_or_else(|| unavailable("a scoped read launch requires COVEN_HOME".to_owned()))?;
        let conn = crate::store::open_store(&crate::api::store_path(coven_home))
            .map_err(|error| unavailable(format!("{error:#}")))?;
        let program = self
            .scoped_harness_program(&launch.harness)
            .map_err(|error| {
                refused(
                    AuthorityProfileErrorCode::RuntimeDowngrade,
                    format!("{error:#}"),
                )
            })?;
        let relay = std::env::current_exe()
            .map_err(|error| unavailable(format!("the relay cannot be located: {error}")))?;
        let owner_home = dirs_next::home_dir();
        let scoped = crate::automations::trusted_launch::ScopedLaunch {
            coven_home,
            projection,
            harness: &launch.harness,
            session_id: &launch.id,
            project: Path::new(&launch.cwd),
            program: &program,
            relay: &relay,
            owner_home: owner_home.as_deref(),
            deadline: run_deadline(&conn, projection.attempt_id.as_str()),
        };
        crate::automations::trusted_launch::prepare(&conn, &scoped, UtcTime::now())
            .map_err(|refusal| refused(refusal.code(), refusal.to_string()))
    }

    fn begin_launch(&self) -> Result<LiveLaunchAdmission> {
        self.launch_gate.begin()
    }

    #[allow(dead_code)]
    pub fn register(
        &self,
        session_id: String,
        input: Box<dyn Write + Send>,
        killer: Box<dyn RuntimeKiller>,
    ) -> Result<()> {
        self.register_kind(session_id, LiveSessionKind::Pty, input, killer)
    }

    fn register_kind(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        killer: Box<dyn RuntimeKiller>,
    ) -> Result<()> {
        self.register_kind_with_registration(
            session_id,
            kind,
            input,
            killer,
            Arc::new(LiveSessionRegistration::new(None)),
        )
    }

    fn register_kind_with_registration(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        mut killer: Box<dyn RuntimeKiller>,
        registration: Arc<LiveSessionRegistration>,
    ) -> Result<()> {
        if self.shutting_down.load(Ordering::Acquire) {
            return reject_registration_during_shutdown(killer.as_mut());
        }
        self.register_kind_after_initial_shutdown_check(
            session_id,
            kind,
            input,
            killer,
            registration,
        )
    }

    fn register_kind_after_initial_shutdown_check(
        &self,
        session_id: String,
        kind: LiveSessionKind,
        input: Box<dyn Write + Send>,
        mut killer: Box<dyn RuntimeKiller>,
        registration: Arc<LiveSessionRegistration>,
    ) -> Result<()> {
        let process_group = killer.process_group();
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
        if self.shutting_down.load(Ordering::Acquire) {
            // The launch may have passed the first admission check and spawned
            // while shutdown was waiting for this registry lock. Never run a
            // potentially blocking process-tree kill while holding that lock.
            drop(sessions);
            return reject_registration_during_shutdown(killer.as_mut());
        }
        let replaced = sessions.insert(
            session_id.clone(),
            LiveSessionHandle {
                kind,
                input: Arc::new(Mutex::new(input)),
                killer: Arc::new(Mutex::new(killer)),
                registration: Arc::clone(&registration),
                process_group,
            },
        );
        let removed = if registration.exited.load(Ordering::Acquire)
            && sessions
                .get(&session_id)
                .is_some_and(|handle| Arc::ptr_eq(&handle.registration, &registration))
        {
            sessions.remove(&session_id)
        } else {
            None
        };
        drop(sessions);
        drop(replaced);
        drop(removed);
        self.track_liveness(session_id, registration);
        Ok(())
    }

    fn track_liveness(&self, session_id: String, registration: Arc<LiveSessionRegistration>) {
        self.liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                session_id,
                TrackedRegistration {
                    registration,
                    missing_since: None,
                },
            );
    }

    /// Registrations whose harness has been missing for at least
    /// [`LOST_SESSION_GRACE`] as of `now`. A harness is missing once its
    /// registration has left the live registry, or while its process group
    /// is gone according to `group_live`. The second case catches an exit
    /// observer that never returned.
    fn lost_sessions(&self, now: Instant, group_live: impl Fn(u32) -> bool) -> Vec<LostSession> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Vec::new();
        }
        let registered: Vec<(String, Arc<LiveSessionRegistration>, Option<u32>)> = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|(id, handle)| {
                (
                    id.clone(),
                    Arc::clone(&handle.registration),
                    handle.process_group,
                )
            })
            .collect();
        // Probe outside the registry lock, which also guards input and kill.
        let live: HashMap<String, Arc<LiveSessionRegistration>> = registered
            .into_iter()
            .filter(|(_, _, group)| group.is_none_or(&group_live))
            .map(|(id, registration, _)| (id, registration))
            .collect();
        let mut liveness = self
            .liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut lost = Vec::new();
        for (id, tracked) in liveness.iter_mut() {
            if live
                .get(id)
                .is_some_and(|registration| Arc::ptr_eq(registration, &tracked.registration))
            {
                tracked.missing_since = None;
                continue;
            }
            let since = *tracked.missing_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= LOST_SESSION_GRACE {
                lost.push(LostSession {
                    id: id.clone(),
                    registration: Arc::clone(&tracked.registration),
                });
            }
        }
        lost.sort_by(|left, right| left.id.cmp(&right.id));
        lost
    }

    /// Orphan each lost session whose row still says `running`, release the
    /// registry handle a stuck exit observer would otherwise hold until
    /// restart, and stop tracking it. Returns the ids this call orphaned.
    /// A row that is already terminal, external, or gone keeps its status.
    /// A late exit still overwrites `orphaned` with the harness's real result.
    fn settle_lost_sessions(
        &self,
        conn: &rusqlite::Connection,
        lost: &[LostSession],
        updated_at: &str,
    ) -> Vec<String> {
        let mut orphaned = Vec::new();
        let mut settled = Vec::new();
        for session in lost {
            if !self.still_missing(session) {
                continue;
            }
            match crate::store::mark_session_orphaned_if_running(conn, &session.id, updated_at) {
                Ok(changed) => {
                    if changed {
                        orphaned.push(session.id.clone());
                    }
                    settled.push(session);
                }
                Err(error) => eprintln!(
                    "coven daemon: liveness sweep could not reconcile session `{}`: {error:#}",
                    session.id
                ),
            }
        }
        for session in &settled {
            // The same cleanup a normal exit runs. It removes the handle only
            // while this exact registration is still the registered one.
            LiveSessionExitCleanup {
                session_id: session.id.clone(),
                sessions: Arc::downgrade(&self.sessions),
                registration: Arc::clone(&session.registration),
            }
            .mark_exited();
        }
        let mut liveness = self
            .liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for session in settled {
            if liveness
                .get(&session.id)
                .is_some_and(|tracked| Arc::ptr_eq(&tracked.registration, &session.registration))
            {
                liveness.remove(&session.id);
            }
        }
        orphaned
    }

    /// Whether `session`'s registration is still the tracked one and still
    /// missing. A newer registration under the same id resets tracking.
    fn still_missing(&self, session: &LostSession) -> bool {
        self.liveness
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&session.id)
            .is_some_and(|tracked| {
                Arc::ptr_eq(&tracked.registration, &session.registration)
                    && tracked.missing_since.is_some()
            })
    }

    /// Stop admitting sessions, remove every owned handle, and explicitly
    /// terminate each process tree. Dropping the handles remains a containment
    /// backstop (notably KILL_ON_JOB_CLOSE on Windows), while this method gives
    /// graceful daemon shutdown a checked, observable cancellation path.
    fn shutdown_all(&self) -> Result<()> {
        self.shutdown_all_before(None)
    }

    fn shutdown_all_until(&self, deadline: Instant) -> Result<()> {
        self.shutdown_all_before(Some(deadline))
    }

    fn shutdown_all_before(&self, outer_deadline: Option<Instant>) -> Result<()> {
        if let Some(worker) = &self.host_worker {
            worker.stop();
        }
        self.shutting_down.store(true, Ordering::Release);
        // No prompt bytes are delivered while an admission remains in this
        // gate. Closing it makes every pre-registration launcher either fail
        // registration and kill its exact tree or finish registering that tree
        // before shutdown drains the live map. This is also the barrier that
        // keeps a detached Unix request thread from losing a locally owned
        // setsid child when the daemon process exits.
        let admission_failure = match outer_deadline {
            Some(deadline) => self.launch_gate.close_and_wait_before(Some(deadline)),
            None => self.launch_gate.close_and_wait(),
        }
        .err();
        let handles = {
            let mut sessions = match self.sessions.lock() {
                Ok(sessions) => sessions,
                Err(poisoned) => poisoned.into_inner(),
            };
            sessions
                .drain()
                .map(|(_, handle)| handle)
                .collect::<Vec<_>>()
        };
        let mut failures = Vec::new();
        if let Some(error) = admission_failure {
            failures.push(format!("{error:#}"));
        }
        for handle in &handles {
            let result = match handle.killer.lock() {
                Ok(mut killer) => killer.signal_shutdown(),
                Err(poisoned) => poisoned.into_inner().signal_shutdown(),
            };
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
        }
        // All trees have been signaled before any wait begins. Share one
        // deadline across the set so shutdown remains bounded instead of
        // multiplying the wait budget by the number of live sessions.
        let quiescence_deadline = Instant::now() + Duration::from_secs(1);
        let quiescence_deadline =
            outer_deadline.map_or(quiescence_deadline, |outer| outer.min(quiescence_deadline));
        for handle in handles {
            let remaining = quiescence_deadline.saturating_duration_since(Instant::now());
            let result = match handle.killer.lock() {
                Ok(mut killer) => killer.wait_for_shutdown_quiescence(remaining),
                Err(poisoned) => poisoned
                    .into_inner()
                    .wait_for_shutdown_quiescence(remaining),
            };
            if let Err(error) = result {
                failures.push(format!("{error:#}"));
            }
            handle.registration.finish_scoped();
        }
        anyhow::ensure!(
            failures.is_empty(),
            "failed to terminate {} live session process tree(s): {}",
            failures.len(),
            failures.join("; ")
        );
        Ok(())
    }

    #[cfg(test)]
    fn observer_for_session(
        &self,
        session_id: String,
    ) -> (
        pty_runner::DetachedPtyObserver,
        Arc<LiveSessionRegistration>,
    ) {
        self.observer_for_session_with_writer(session_id, None)
    }

    fn observer_for_session_with_writer(
        &self,
        session_id: String,
        writer: Option<crate::maintenance_gate::WriterLease>,
    ) -> (
        pty_runner::DetachedPtyObserver,
        Arc<LiveSessionRegistration>,
    ) {
        let registration = Arc::new(LiveSessionRegistration::new(writer));
        let cleanup = LiveSessionExitCleanup {
            session_id: session_id.clone(),
            sessions: Arc::downgrade(&self.sessions),
            registration: Arc::clone(&registration),
        };
        (
            output_observer_with_cleanup(self.event_writer.clone(), session_id, Some(cleanup)),
            registration,
        )
    }
}

/// When the run `attempt_id` belongs to times out, as an instant, if it has a
/// timeout the store can read.
#[cfg(unix)]
fn run_deadline(conn: &rusqlite::Connection, attempt_id: &str) -> Option<Instant> {
    use rusqlite::OptionalExtension;
    let timeout_at: String = conn
        .query_row(
            "SELECT r.timeout_at FROM automation_runs AS r
             JOIN automation_attempts AS a ON a.run_id = r.id
             WHERE a.id = ?1",
            [attempt_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()?;
    let timeout_at = crate::timestamp::parse_rfc3339(&timeout_at).ok()?;
    let remaining = Duration::try_from(timeout_at - UtcTime::now()).unwrap_or(Duration::ZERO);
    Some(Instant::now() + remaining)
}

fn reject_registration_during_shutdown(killer: &mut dyn RuntimeKiller) -> Result<()> {
    const REJECTION: &str = "daemon is shutting down; refusing to register a new live session";
    match killer.kill() {
        Ok(()) => anyhow::bail!(REJECTION),
        Err(error) => anyhow::bail!(
            "{REJECTION}; failed to terminate the rejected session process tree: {error:#}"
        ),
    }
}

/// Claude Code shows a "Do you trust the files in this folder?" dialog the
/// first time it opens an *interactive* session in a directory it hasn't seen.
/// That dialog is NOT governed by `--permission-mode`, so an unattended cave
/// task session launched in a fresh directory stalls on it. (Only the
/// interactive TUI path hits this — `-p`/stream launches skip the trust dialog
/// per `claude --help`.) Pre-seed the trust decision in `~/.claude.json` — the
/// same state the dialog writes on "Yes" — so these sessions start cleanly.
fn ensure_claude_trusts_dir(dir: &str) {
    let Some(home) = dirs_next::home_dir() else {
        return;
    };
    ensure_dir_trusted_in_config(&home.join(".claude.json"), dir);
}

/// Core of [`ensure_claude_trusts_dir`], split out so it can be unit-tested
/// against an arbitrary config path. Best-effort: every failure is swallowed
/// so trust-seeding can never block a launch. Only writes when the directory
/// isn't already trusted, to stay off this shared file (Claude Code rewrites
/// it constantly) in the common case.
fn ensure_dir_trusted_in_config(config_path: &std::path::Path, dir: &str) {
    // Claude Code keys `projects` by the canonicalized absolute path
    // (e.g. macOS resolves `/tmp/x` to `/private/tmp/x`). Match that so the
    // seeded entry is the one the trust check actually looks up.
    let key = std::fs::canonicalize(dir)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| dir.to_string());

    let mut root: serde_json::Value = std::fs::read_to_string(config_path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let already_trusted = root
        .get("projects")
        .and_then(|p| p.get(&key))
        .and_then(|e| e.get("hasTrustDialogAccepted"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if already_trusted {
        return;
    }

    let Some(obj) = root.as_object_mut() else {
        return;
    };
    let Some(projects) = obj
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return;
    };
    let Some(entry) = projects
        .entry(key)
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return;
    };
    entry.insert(
        "hasTrustDialogAccepted".to_string(),
        serde_json::Value::Bool(true),
    );

    let Ok(serialized) = serde_json::to_string(&root) else {
        return;
    };
    // Atomic write: a uniquely-named temp in the same dir + rename, mirroring
    // Claude Code's own update strategy so a concurrent writer never sees a
    // half-written config. The temp inherits 0600 so we never widen the
    // permissions of a file that can hold credentials.
    let seq = CLAUDE_JSON_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = config_path.with_file_name(format!(
        ".claude.json.coven-{}-{}.tmp",
        std::process::id(),
        seq
    ));
    if std::fs::write(&tmp, serialized).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    if std::fs::rename(&tmp, config_path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

static CLAUDE_JSON_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl SessionRuntime for LiveSessionRuntime {
    fn registration_writer(&self) -> Option<&crate::store::registration::RegistrationWriter> {
        Some(&self.registration)
    }

    fn store_pool(&self) -> Option<&crate::store::pool::StorePool> {
        Some(&self.store_pool)
    }

    fn host_worker(&self) -> Option<&crate::host_sync::Workers> {
        self.host_worker.as_ref()
    }

    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launch_session_inner(launch, None, None, false)
    }

    fn launch_session_with_writer(
        &self,
        launch: &SessionLaunch,
        writer: crate::maintenance_gate::WriterLease,
    ) -> Result<()> {
        self.launch_session_inner(launch, Some(writer), None, false)
    }

    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.launch_session_inner(launch, writer, Some(ownership_established), false)
    }

    fn launch_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        self.launch_session_inner(launch, writer, Some(ownership_established), true)
    }

    /// The daemon enforces a projection by launching under the runtime
    /// envelope it pins, so it accepts exactly the projections that pin one.
    fn accepts_automation_authority_projection(&self) -> bool {
        true
    }

    /// A scoped read envelope also needs an admitted harness version and
    /// the owner's key, checked as admission will check them.
    fn preflight_authority_launch(
        &self,
        harness: &str,
        envelope: &'static crate::automations::runtime_envelope::RuntimeEnvelope,
    ) -> Result<()> {
        #[cfg(unix)]
        if envelope.service.is_some() {
            anyhow::ensure!(
                harness == envelope.harness,
                crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
            );
            let coven_home = self
                .coven_home
                .as_deref()
                .context("a scoped read launch requires COVEN_HOME")?;
            let program = self.scoped_harness_program(harness)?;
            return crate::automations::scoped_read::admission::preflight(
                coven_home, envelope, &program,
            )
            .map(|_| ())
            .map_err(anyhow::Error::new);
        }
        let _ = harness;
        anyhow::ensure!(
            crate::automations::runtime_envelope::is_launchable(envelope),
            crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
        );
        Ok(())
    }

    fn launch_authorized_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        authority: Option<
            &crate::automations::authority_projection::AutomationAuthorityConsumerProjection,
        >,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        let unsupported = || anyhow::anyhow!(crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED);
        let envelope = match authority {
            None => None,
            Some(_)
                if launch.launch_mode != crate::harness::HarnessLaunchMode::NonInteractive
                    || launch.conversation.is_some()
                    || launch.launch_policy.is_some() =>
            {
                return Err(unsupported());
            }
            // The scoped read envelope never starts from its arguments: only
            // `trusted_launch::prepare` admits it, under the store gate.
            #[cfg(unix)]
            Some(projection)
                if crate::automations::runtime_envelope::by_descriptor_digest(
                    projection.runtime.descriptor_digest.value.as_str(),
                )
                .is_some_and(|envelope| envelope.service.is_some()) =>
            {
                Some(EnvelopeLaunch::Scoped(Box::new(
                    self.prepare_scoped_launch(launch, projection)?,
                )))
            }
            Some(projection) => Some(EnvelopeLaunch::Args(
                crate::automations::runtime_envelope::for_projection(projection, &launch.harness)
                    .ok_or_else(unsupported)?,
            )),
        };
        self.launch_session_with_envelope(
            launch,
            writer,
            Some(ownership_established),
            true,
            envelope,
        )
    }

    fn launch_main_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
    ) -> Result<crate::main_session_start::StartupOutcome> {
        self.launch_main_session_observed(launch, Duration::from_secs(30), || {
            self.launch_session_inner(launch, writer, None, false)
        })
    }

    fn live_session_accepts_turn(&self, session_id: &str) -> Result<Option<bool>> {
        let kind = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?
            .get(session_id)
            .map(|session| session.kind);
        let mut starts = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?;
        let Some(kind) = kind else {
            starts.remove(session_id);
            return Ok(None);
        };
        Ok(Some(
            !starts.contains_key(session_id) && kind == LiveSessionKind::Stream,
        ))
    }

    fn live_session_is_idle(&self, session_id: &str) -> Result<bool> {
        if self.live_session_accepts_turn(session_id)? != Some(true) {
            return Ok(false);
        }
        let sessions = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
        let Some(session) = sessions.get(session_id) else {
            return Ok(false);
        };
        let turns = session
            .registration
            .stream_turns
            .lock()
            .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?;
        Ok(turns.idle())
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        LiveSessionRuntime::send_input(self, session_id, payload)
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        LiveSessionRuntime::kill_session(self, session_id)
    }

    fn with_session_event_boundary(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
        request_adoption_id: Option<&str>,
        action: &mut dyn FnMut() -> SessionEventBoundaryResult,
    ) -> Option<SessionEventBoundaryResult> {
        let writer = self.event_writer.as_ref()?;
        Some((|| -> SessionEventBoundaryResult {
            match kind {
                "input" => {
                    let reservation = writer
                        .reserve_record(session_id, kind, payload.clone(), request_adoption_id)
                        .map_err(SessionEventBoundaryError::Persistence)?;
                    match action() {
                        Ok(()) => reservation
                            .commit()
                            .map_err(SessionEventBoundaryError::Persistence),
                        Err(error) => {
                            reservation.cancel();
                            Err(error)
                        }
                    }
                }
                "kill" => {
                    let registration = {
                        let sessions = self.sessions.lock().map_err(|_| {
                            SessionEventBoundaryError::Coordination(anyhow::anyhow!(
                                "live session registry lock poisoned"
                            ))
                        })?;
                        sessions
                            .get(session_id)
                            .map(|handle| Arc::clone(&handle.registration))
                            .ok_or_else(|| {
                                SessionEventBoundaryError::Runtime(anyhow::Error::new(
                                    NotLiveError {
                                        session_id: session_id.to_string(),
                                    },
                                ))
                            })?
                    };
                    let _event_order = registration.event_order.lock().map_err(|_| {
                        SessionEventBoundaryError::Coordination(anyhow::anyhow!(
                            "live session event-order lock poisoned"
                        ))
                    })?;
                    action()?;
                    writer
                        .record(session_id, kind, payload.clone())
                        .map_err(SessionEventBoundaryError::Persistence)
                }
                _ => {
                    action()?;
                    writer
                        .record(session_id, kind, payload.clone())
                        .map_err(SessionEventBoundaryError::Persistence)
                }
            }
        })())
    }

    fn record_session_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Result<()>> {
        self.event_writer
            .as_ref()
            .map(|writer| writer.record(session_id, kind, payload.clone()))
    }

    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        self.event_writer
            .as_ref()
            .map(|writer| writer.can_record_critical_payload(payload))
    }

    /// Must stay in this trait impl: `api::handle_request_with_runtime` reaches
    /// the runtime through `&dyn SessionRuntime`, so an inherent method of the
    /// same name is unreachable and `GET /health` silently falls back to the
    /// trait's `None` default.
    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        self.event_writer
            .as_ref()
            .map(crate::event_writer::EventWriter::health)
    }

    fn adoption_resolution_health(&self) -> Option<crate::adoption_resolution::ResolutionHealth> {
        self.adoption_resolution.clone()
    }
}

impl LiveSessionRuntime {
    fn apply_writer_participant(
        command: &mut pty_runner::HarnessCommand,
        writer: Option<&crate::maintenance_gate::WriterLease>,
    ) -> Result<()> {
        if let Some(writer) = writer {
            command.set_environment_override(
                crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV,
                Some(writer.participant_capability()?),
            );
        }
        Ok(())
    }

    fn launch_main_session_observed(
        &self,
        launch: &SessionLaunch,
        startup_budget: Duration,
        execute: impl FnOnce() -> Result<()>,
    ) -> Result<crate::main_session_start::StartupOutcome> {
        use crate::main_session_start::{StartupMonitor, StartupOutcome};
        anyhow::ensure!(
            crate::main_session_start::supports_harness(&launch.harness),
            "main-session startup observation requires Claude or Codex"
        );
        let (monitor, receiver) = StartupMonitor::with_budget(&launch.harness, startup_budget);
        {
            let mut starts = self
                .main_session_starts
                .lock()
                .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?;
            anyhow::ensure!(
                !starts.contains_key(&launch.id),
                "main-session launch already pending"
            );
            starts.insert(launch.id.clone(), Arc::clone(&monitor));
        }
        // Both initial prompt delivery and this readiness wait use the same
        // deadline. Prompt writers own their input handles independently, so a
        // failed kill can return retained ownership without wedging this thread.
        let launched = execute();
        let mut outcome = match launched {
            Ok(()) => receiver
                .recv_timeout(monitor.remaining())
                .context(
                    "harness did not report its conversation identity within the startup budget",
                )
                .and_then(|outcome| outcome.map_err(anyhow::Error::msg)),
            Err(error) => {
                if error
                    .downcast_ref::<RuntimeOwnershipRetainedError>()
                    .is_some()
                {
                    return Err(error);
                }
                recover_startup_after_launch_error(
                    error,
                    || receiver.recv_timeout(monitor.remaining()).ok(),
                    || receiver.try_recv().ok(),
                )
            }
        };
        if monitor.timed_out() {
            outcome = Err(anyhow::anyhow!(
                "harness exceeded main-session startup budget"
            ));
        }
        if !matches!(outcome, Ok(StartupOutcome::Ready(_))) {
            if let Err(error) = self.kill_session(&launch.id) {
                if error.downcast_ref::<NotLiveError>().is_none() {
                    return Err(anyhow::Error::new(RuntimeOwnershipRetainedError));
                }
            }
        }
        self.main_session_starts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&launch.id);
        outcome
    }

    fn launch_session_inner(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
    ) -> Result<()> {
        self.launch_session_with_envelope(
            launch,
            writer,
            ownership_established,
            strict_containment,
            None,
        )
    }

    /// Launches `launch`, under `envelope` when Runtime Authority pins one.
    /// An envelope launch is built from the envelope alone and runs strictly
    /// contained, with stderr wrapped as stream events, so its whole output is
    /// the harness's event stream.
    fn launch_session_with_envelope(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        envelope: Option<EnvelopeLaunch>,
    ) -> Result<()> {
        anyhow::ensure!(
            envelope.is_none() || strict_containment,
            "a Runtime Authority envelope launch must be strictly contained"
        );
        if let Some(EnvelopeLaunch::Args(envelope)) = &envelope {
            // A scoped read envelope's arguments name a service only an
            // admitted launch provides.
            anyhow::ensure!(
                envelope.service.is_none(),
                crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
            );
        }
        let enveloped = envelope.is_some();
        if self.shutting_down.load(Ordering::Acquire) {
            self.record_no_process_receipt(launch, strict_containment)?;
            return Err(anyhow::Error::new(
                crate::api::RuntimeLaunchAdmissionClosedError,
            ));
        }
        let familiar_ctx = match (&self.coven_home, launch.familiar_id.as_deref()) {
            (Some(home), familiar_id) => {
                crate::familiar_identity::resolve_optional(home, familiar_id)?
            }
            (None, Some(familiar_id)) => {
                anyhow::bail!("cannot resolve familiar `{familiar_id}` without COVEN_HOME")
            }
            (None, None) => None,
        };
        let launch_options = crate::harness::HarnessLaunchOptions {
            model: launch.model.as_deref(),
            launch_policy: launch.launch_policy.as_ref(),
            ..Default::default()
        };
        #[cfg(unix)]
        let mut scoped = None;
        let mut command = if let Some(envelope) = envelope {
            match envelope {
                EnvelopeLaunch::Args(envelope) => pty_runner::build_envelope_harness_command(
                    &launch.harness,
                    envelope.args,
                    &launch.prompt,
                    Path::new(&launch.cwd),
                    familiar_ctx.as_ref(),
                    launch.model.as_deref(),
                )?,
                #[cfg(unix)]
                EnvelopeLaunch::Scoped(prepared) => {
                    // Its environment is exactly the envelope's: no writer
                    // capability joins it.
                    anyhow::ensure!(
                        writer.is_none(),
                        "a scoped read launch takes no maintenance writer"
                    );
                    let command = pty_runner::build_scoped_harness_command(
                        &launch.harness,
                        &prepared,
                        &launch.prompt,
                        familiar_ctx.as_ref(),
                        launch.model.as_deref(),
                    )?;
                    scoped = Some(*prepared);
                    command
                }
            }
        } else if launch.harness == "codex"
            && launch.launch_mode == crate::harness::HarnessLaunchMode::NonInteractive
        {
            pty_runner::build_piped_harness_command_with_conversation(
                &launch.harness,
                &launch.prompt,
                Path::new(&launch.cwd),
                launch.launch_mode,
                launch.conversation.as_ref(),
                familiar_ctx.as_ref(),
                launch_options,
            )?
        } else {
            pty_runner::build_harness_command_with_conversation(
                &launch.harness,
                &launch.prompt,
                Path::new(&launch.cwd),
                launch.launch_mode,
                launch.conversation.as_ref(),
                familiar_ctx.as_ref(),
                launch_options,
            )?
        };
        if strict_containment {
            let coven_home = self
                .coven_home
                .as_deref()
                .context("strict automation containment requires COVEN_HOME")?;
            let receipt_path =
                crate::automations::runner::containment_receipt_path(coven_home, &launch.id);
            let receipt_dir = receipt_path
                .parent()
                .context("automation containment receipt path has no parent")?;
            std::fs::create_dir_all(receipt_dir).with_context(|| {
                format!(
                    "failed creating automation containment receipt directory `{}`",
                    receipt_dir.display()
                )
            })?;
            match std::fs::remove_file(&receipt_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed resetting automation containment receipt `{}`",
                            receipt_path.display()
                        )
                    });
                }
            }
            command.set_environment_override(
                pty_runner::CONTAINMENT_RECEIPT_ENV,
                Some(receipt_path.to_string_lossy().into_owned()),
            );
        }
        Self::apply_writer_participant(&mut command, writer.as_ref())?;
        self.launch_prepared_session_holding(
            launch,
            writer,
            command,
            ownership_established,
            strict_containment,
            enveloped,
            #[cfg(unix)]
            scoped,
        )
    }

    #[cfg(test)]
    fn launch_prepared_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        command: pty_runner::HarnessCommand,
        ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        wrap_stderr: bool,
    ) -> Result<()> {
        self.launch_prepared_session_holding(
            launch,
            writer,
            command,
            ownership_established,
            strict_containment,
            wrap_stderr,
            #[cfg(unix)]
            None,
        )
    }

    /// [`Self::launch_prepared_session`], with the registration owning a
    /// scoped read launch's `scoped` admitted launch.
    #[allow(clippy::too_many_arguments)]
    fn launch_prepared_session_holding(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        command: pty_runner::HarnessCommand,
        mut ownership_established: Option<&mut dyn FnMut() -> Result<()>>,
        strict_containment: bool,
        wrap_stderr: bool,
        #[cfg(unix)] scoped: Option<crate::automations::scoped_read::admission::Prepared>,
    ) -> Result<()> {
        let (observer, registration) =
            self.observer_for_session_with_writer(launch.id.clone(), writer);
        // From here the registration owns the scoped launch: the session's
        // exit, kill or shutdown finishes it, and a launch that fails before
        // then drops it, which closes the channel and removes the folder.
        #[cfg(unix)]
        if let Some(prepared) = scoped {
            registration.hold_scoped(prepared);
        }
        let startup = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?
            .get(&launch.id)
            .cloned();
        let status_observer = startup.as_ref().map(|monitor| monitor.status_observer());
        let status_observer = if launch.launch_mode == crate::harness::HarnessLaunchMode::Stream {
            Some(registration.stream_status_observer(status_observer))
        } else {
            status_observer
        };
        let observer = Some(match startup.as_ref() {
            Some(monitor) => monitor.observe_exit(observer),
            None => observer,
        });
        // Hold admission from before the OS spawn until the exact process-tree
        // handle is in the live registry. Shutdown closes and drains this gate,
        // so a detached request handler cannot lose a pre-registration Unix
        // process group when the daemon exits.
        let launch_admission = match self.begin_launch() {
            Ok(admission) => admission,
            Err(error)
                if error
                    .downcast_ref::<crate::api::RuntimeLaunchAdmissionClosedError>()
                    .is_some() =>
            {
                self.record_no_process_receipt(launch, strict_containment)?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };

        if launch.launch_mode == crate::harness::HarnessLaunchMode::Stream {
            // Defense in depth: only allow Stream mode for harnesses that
            // actually have a stream-json entrypoint. Without this check
            // the chat's local gating could be bypassed by another client
            // requesting Stream for, say, codex — the daemon would then
            // JSON-wrap stdin into a one-shot `codex exec` process that
            // doesn't understand it.
            if !crate::harness::harness_supports_stream_mode(&launch.harness) {
                anyhow::bail!(
                    "harness `{}` does not support stream-mode launches; use launchMode `nonInteractive` instead",
                    launch.harness
                );
            }
            let stream_protocol = crate::harness::declared_stream_protocol(&launch.harness);
            let edit_turn = matches!(
                launch.launch_policy,
                Some(crate::harness::LaunchPolicy::AntigravityEditTurn)
            );
            if edit_turn {
                anyhow::ensure!(
                    launch.harness == "agy"
                        && launch.stream_text
                        && !strict_containment
                        && !launch.prompt.trim().is_empty()
                        && launch.cwd == launch.project_root
                        && stream_protocol == crate::harness::StreamProtocol::AgyStreamJson,
                    "Expected one Antigravity project edit"
                );
            }
            let (piped, _provisional_killer) = launch_admission.spawn_owned(|publish| {
                let piped = pty_runner::spawn_piped_stream_session(
                    &command,
                    observer,
                    status_observer,
                    stream_protocol,
                    launch.stream_text
                        && matches!(launch.harness.as_str(), "claude" | "agy")
                        && !strict_containment,
                )?;
                let killer: Box<dyn RuntimeKiller> = Box::new(piped.cancellation_handle());
                publish(killer)?;
                Ok(piped)
            })?;
            let activation = piped.activate(|input, process_tree| {
                self.register_kind_with_registration(
                    launch.id.clone(),
                    if edit_turn {
                        LiveSessionKind::EditTurn
                    } else {
                        LiveSessionKind::Stream
                    },
                    input,
                    Box::new(process_tree),
                    registration,
                )?;
                launch_admission.release();
                publish_established_runtime_ownership(&mut ownership_established)?;
                anyhow::ensure!(
                    !startup.as_ref().is_some_and(|monitor| monitor.timed_out()),
                    "harness exceeded main-session startup budget before prompt delivery"
                );
                Ok(())
            });
            self.classify_piped_activation_result(activation)?;
            // Cancellation registration and adopted `running` publication
            // both precede the first stream-json user message. A child that
            // stops reading can still block this per-session input lock, but
            // daemon shutdown or /kill owns an independent strict process-tree
            // handle and can interrupt the write without waiting for that lock.
            self.deliver_initial_stream_prompt(launch)?;
            return Ok(());
        }

        // Noninteractive Codex is a machine-owned one-shot on every platform:
        // ordinary pipes carry its complete prompt on stdin and keep argv
        // bounded. Windows additionally routes every noninteractive harness
        // here because ConPTY can terminate those children immediately.
        if launch.launch_mode == crate::harness::HarnessLaunchMode::NonInteractive
            && (strict_containment || cfg!(windows) || launch.harness == "codex")
        {
            let (piped, _provisional_killer) = launch_admission.spawn_owned(|publish| {
                let piped = pty_runner::spawn_piped_with_status_observer(
                    &command,
                    observer,
                    wrap_stderr,
                    status_observer,
                )?;
                let killer: Box<dyn RuntimeKiller> = Box::new(piped.cancellation_handle());
                publish(killer)?;
                Ok(piped)
            })?;
            let register = |input, process_tree| {
                self.register_kind_with_registration(
                    launch.id.clone(),
                    LiveSessionKind::Pty,
                    input,
                    Box::new(process_tree),
                    registration,
                )?;
                launch_admission.release();
                publish_established_runtime_ownership(&mut ownership_established)?;
                anyhow::ensure!(
                    !startup.as_ref().is_some_and(|monitor| monitor.timed_out()),
                    "harness exceeded main-session startup budget before prompt delivery"
                );
                Ok(())
            };
            let activation = match startup.as_ref() {
                Some(monitor) => piped.activate_with_prompt_timeout(monitor.remaining(), register),
                None => piped.activate(register),
            };
            return self.classify_piped_activation_result(activation);
        }

        // Interactive claude launches hit the workspace trust dialog (not
        // covered by `--permission-mode`); pre-trust the cwd so unattended
        // task sessions don't stall on it. No-op for other harnesses and for
        // `-p`/stream modes, which skip the dialog.
        if launch.harness == "claude"
            && launch.launch_mode == crate::harness::HarnessLaunchMode::Interactive
        {
            ensure_claude_trusts_dir(&launch.cwd);
        }

        let (input, provisional_killer) = launch_admission.spawn_owned(|publish| {
            // Arm before spawn, even when the child exits immediately.
            #[cfg(windows)]
            let drained = windows_pty_stop::arm(&registration)?;
            let detached = pty_runner::spawn_detached_with_observer(&command, observer)?;
            let killer: Box<dyn RuntimeKiller> = Box::new(DetachedPtyKiller {
                killer: detached.killer,
                process_id: detached.process_id,
            });
            #[cfg(windows)]
            let killer = windows_pty_stop::wrap(killer, drained);
            publish(killer)?;
            Ok(detached.input)
        })?;
        self.register_kind_with_registration(
            launch.id.clone(),
            LiveSessionKind::Pty,
            input,
            Box::new(provisional_killer),
            registration,
        )?;
        launch_admission.release();
        publish_established_runtime_ownership(&mut ownership_established)
    }

    fn record_no_process_receipt(
        &self,
        launch: &SessionLaunch,
        strict_containment: bool,
    ) -> Result<()> {
        if !strict_containment {
            return Ok(());
        }
        let coven_home = self
            .coven_home
            .as_deref()
            .context("strict automation containment requires COVEN_HOME")?;
        let receipt_path =
            crate::automations::runner::containment_receipt_path(coven_home, &launch.id);
        let receipt_dir = receipt_path
            .parent()
            .context("automation containment receipt path has no parent")?;
        std::fs::create_dir_all(receipt_dir).with_context(|| {
            format!(
                "failed creating automation containment receipt directory `{}`",
                receipt_dir.display()
            )
        })?;
        crate::pty_runner::write_containment_receipt(
            &receipt_path,
            crate::pty_runner::CONTAINMENT_NO_PROCESS_RECEIPT,
        )
        .with_context(|| {
            format!(
                "failed recording no-process automation containment receipt `{}`",
                receipt_path.display()
            )
        })
    }

    fn write_initial_stream_prompt_bounded(
        &self,
        launch: &SessionLaunch,
        budget: Duration,
    ) -> Result<()> {
        let (input, edit_turn) = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            let session = sessions.get(&launch.id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: launch.id.clone(),
                })
            })?;
            anyhow::ensure!(
                matches!(
                    session.kind,
                    LiveSessionKind::Stream | LiveSessionKind::EditTurn
                ),
                "initial stream prompt requires a stream process"
            );
            session
                .registration
                .stream_turns
                .lock()
                .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?
                .begin();
            (
                Arc::clone(&session.input),
                session.kind == LiveSessionKind::EditTurn,
            )
        };
        let prompt = launch.prompt.clone();
        let (completed_tx, completed_rx) = std::sync::mpsc::sync_channel(1);
        let writer = std::thread::Builder::new()
            .name("coven-main-prompt".into())
            .spawn(move || {
                let result = input
                    .lock()
                    .map_err(|_| anyhow::anyhow!("live session input lock poisoned"))
                    .and_then(|mut input| {
                        if edit_turn {
                            // EOF after the approved message, even if the write fails.
                            let mut once =
                                std::mem::replace(&mut *input, Box::new(std::io::sink()));
                            write_stream_message(once.as_mut(), &prompt)
                        } else {
                            write_stream_message(input.as_mut(), &prompt)
                        }
                    });
                let _ = completed_tx.send(result);
            })
            .context("failed to start bounded main-session prompt delivery")?;
        match completed_rx.recv_timeout(budget) {
            Ok(result) => {
                writer
                    .join()
                    .map_err(|_| anyhow::anyhow!("main-session prompt writer panicked"))?;
                result
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                // The worker owns its writer. Caller cleanup uses the separate
                // killer; if that fails, the registered handles remain usable.
                drop(writer);
                anyhow::bail!(
                    "harness exceeded main-session startup budget during initial prompt delivery"
                )
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = writer.join();
                anyhow::bail!("main-session prompt writer stopped without reporting delivery")
            }
        }
    }

    fn deliver_initial_stream_prompt(&self, launch: &SessionLaunch) -> Result<()> {
        if launch.prompt.is_empty() {
            return Ok(());
        }
        let startup = self
            .main_session_starts
            .lock()
            .map_err(|_| anyhow::anyhow!("main-session startup registry lock poisoned"))?
            .get(&launch.id)
            .cloned();
        let delivery = match startup {
            Some(monitor) => self.write_initial_stream_prompt_bounded(launch, monitor.remaining()),
            None if matches!(
                launch.launch_policy,
                Some(crate::harness::LaunchPolicy::AntigravityEditTurn)
            ) =>
            {
                self.write_initial_stream_prompt_bounded(launch, Duration::from_secs(30))
            }
            None => SessionRuntime::send_input(
                self,
                &launch.id,
                &json!({ "data": launch.prompt.as_str() }),
            ),
        };
        if let Err(error) = delivery {
            let cleanup = SessionRuntime::kill_session(self, &launch.id);
            let primary = error.context(format!(
                "stream-mode launch of `{}` failed: child closed stdin before the initial message landed (auth/setup error?)",
                launch.harness
            ));
            return match cleanup {
                Err(_cleanup) if self.runtime_ownership_retained_or_ambiguous(&launch.id) => {
                    Err(anyhow::Error::new(RuntimeOwnershipRetainedError))
                }
                Err(cleanup) => Err(anyhow::anyhow!(
                    "{primary:#}; failed to terminate the rejected stream launch: {cleanup:#}"
                )
                .context(InitialStreamPromptDeliveryFailed)),
                Ok(()) => Err(primary.context(InitialStreamPromptDeliveryFailed)),
            };
        }
        Ok(())
    }

    fn runtime_ownership_retained_or_ambiguous(&self, session_id: &str) -> bool {
        match self.sessions.lock() {
            Ok(sessions) => sessions.contains_key(session_id),
            Err(_) => true,
        }
    }

    fn classify_piped_activation_result(&self, activation: Result<()>) -> Result<()> {
        match activation {
            Err(error)
                if error
                    .downcast_ref::<pty_runner::PipedLaunchCleanupRetainedError>()
                    .is_some() =>
            {
                Err(anyhow::Error::new(RuntimeOwnershipRetainedError))
            }
            result => result,
        }
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        let data = payload
            .get("data")
            .and_then(Value::as_str)
            .context("input payload requires string field `data`")?;
        // Look up the per-session input writer under the map lock, then
        // drop the map lock BEFORE blocking on the actual write. A
        // stream-mode child that's stopped reading stdin can stall the
        // write indefinitely; holding the global map lock during that
        // would wedge every other session op (including a concurrent
        // /kill that wants to recover from exactly this state).
        let (kind, input, registration) = {
            let sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            let session = sessions.get(session_id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: session_id.to_string(),
                })
            })?;
            (
                session.kind,
                Arc::clone(&session.input),
                Arc::clone(&session.registration),
            )
        };
        let mut input = input
            .lock()
            .map_err(|_| anyhow::anyhow!("live session input lock poisoned"))?;
        match kind {
            LiveSessionKind::Pty => {
                input
                    .write_all(data.as_bytes())
                    .context("failed to write input to live session")?;
                #[cfg(all(test, unix))]
                crate::adoption_resolution::faults::pause(
                    crate::adoption_resolution::faults::FaultBoundary::DuringInputDelivery,
                );
                input
                    .flush()
                    .context("failed to flush live session input")?;
            }
            LiveSessionKind::EditTurn => return Err(EditTurnClosed.into()),
            LiveSessionKind::Stream => {
                // Reserve before writing: the child may return a result before
                // the write call returns. Failed writes leave idleness unknown.
                registration
                    .stream_turns
                    .lock()
                    .map_err(|_| anyhow::anyhow!("stream turn state lock poisoned"))?
                    .begin();
                write_stream_message(input.as_mut(), data)?;
            }
        }
        Ok(())
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        // Remove the handle under the map lock, then drop the map lock
        // before doing the actual kill. The killer is in its own
        // `Arc<Mutex>` so a concurrent `send_input` that's blocked on a
        // hung write can't prevent us from issuing the kill.
        let handle = {
            let mut sessions = self
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
            sessions.remove(session_id).ok_or_else(|| {
                anyhow::Error::new(NotLiveError {
                    session_id: session_id.to_string(),
                })
            })?
        };
        let kill_result = {
            let mut killer = handle
                .killer
                .lock()
                .map_err(|_| anyhow::anyhow!("live session killer lock poisoned"))?;
            killer.kill()
        };
        if let Err(error) = kill_result {
            // A quiescence timeout does not prove the strict owner is safe to
            // discard. Retain the exact input/killer handle for a retry unless
            // the exit callback already proved the process gone or daemon
            // shutdown has taken over containment.
            if !handle.registration.exited.load(Ordering::Acquire)
                && !self.shutting_down.load(Ordering::Acquire)
            {
                let mut sessions = self
                    .sessions
                    .lock()
                    .map_err(|_| anyhow::anyhow!("live session registry lock poisoned"))?;
                if !handle.registration.exited.load(Ordering::Acquire)
                    && !self.shutting_down.load(Ordering::Acquire)
                    && !sessions.contains_key(session_id)
                {
                    sessions.insert(session_id.to_string(), handle);
                }
            }
            return Err(error);
        }
        handle.registration.finish_scoped();
        Ok(())
    }
}

fn publish_established_runtime_ownership(
    ownership_established: &mut Option<&mut dyn FnMut() -> Result<()>>,
) -> Result<()> {
    match ownership_established.take() {
        Some(publish) => publish(),
        None => Ok(()),
    }
}

impl Drop for LiveSessionRuntime {
    fn drop(&mut self) {
        if self.shutting_down.load(Ordering::Acquire) {
            // An explicit shutdown has already spent its shared allowance.
            // Retry exact-tree signals/backstops with ZERO wait budget; never
            // renew admission/quiescence waits during error-path unwinding.
            let _ = self.shutdown_all_until(Instant::now());
        } else {
            let _ = self.shutdown_all();
        }
    }
}

/// Wrap raw user text in claude's stream-json user-message envelope and
/// write it to `input`, followed by a newline so the child reads it
/// immediately. Used by both the launch-time initial message and by the
/// per-turn `send_input` path.
fn write_stream_message(input: &mut dyn Write, text: &str) -> Result<()> {
    let envelope = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {"type": "text", "text": text}
            ]
        }
    });
    let mut line =
        serde_json::to_string(&envelope).context("failed to encode stream-json user envelope")?;
    line.push('\n');
    input
        .write_all(line.as_bytes())
        .context("failed to write stream-json message to live session")?;
    input
        .flush()
        .context("failed to flush stream-json message to live session")?;
    Ok(())
}

impl RuntimeKiller for pty_runner::StrictChildProcessTree {
    fn kill(&mut self) -> Result<()> {
        self.terminate_tree()
            .context("failed to terminate contained piped harness process tree")
    }
}

impl RuntimeKiller for pty_runner::SharedStrictChildProcessTree {
    fn kill(&mut self) -> Result<()> {
        self.terminate_and_wait(Duration::from_secs(1))
            .context("failed to terminate and quiesce contained piped harness process tree")
    }

    fn signal_shutdown(&mut self) -> Result<()> {
        self.terminate_tree()
            .context("failed to terminate contained piped harness process tree")
    }

    fn wait_for_shutdown_quiescence(&mut self, timeout: Duration) -> Result<()> {
        pty_runner::SharedStrictChildProcessTree::wait_for_shutdown_quiescence(self, timeout)
            .context("contained piped harness process tree did not finish shutdown cleanup")
    }

    fn process_group(&self) -> Option<u32> {
        pty_runner::SharedStrictChildProcessTree::process_group(self)
    }
}

impl RuntimeKiller for Box<dyn portable_pty::ChildKiller + Send + Sync> {
    fn kill(&mut self) -> Result<()> {
        self.as_mut().kill().context("failed to kill live session")
    }
}

#[cfg(any(windows, test))]
mod windows_pty_stop;

/// A detached PTY session's killer plus its root pid. The PTY spawn makes the
/// root a session leader, so on Unix that pid is also the process group.
struct DetachedPtyKiller {
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    process_id: Option<u32>,
}

impl RuntimeKiller for DetachedPtyKiller {
    fn kill(&mut self) -> Result<()> {
        self.killer.kill()
    }

    fn process_group(&self) -> Option<u32> {
        if cfg!(unix) {
            self.process_id
        } else {
            None
        }
    }
}

#[cfg(test)]
fn output_observer(coven_home: PathBuf, session_id: String) -> pty_runner::DetachedPtyObserver {
    let writer =
        crate::event_writer::EventWriter::start(coven_home).expect("test event writer must start");
    output_observer_with_cleanup(Some(writer), session_id, None)
}

fn output_observer_with_cleanup(
    writer: Option<crate::event_writer::EventWriter>,
    session_id: String,
    cleanup: Option<LiveSessionExitCleanup>,
) -> pty_runner::DetachedPtyObserver {
    let output_writer = writer.clone();
    let output_session_id = session_id.clone();
    let exit_writer = writer;
    let exit_session_id = session_id;
    // The piped runner drains stdout and stderr independently.  Serialize the
    // final output submission with exit so a late stderr callback cannot add a
    // newly accepted output event after the exit barrier has committed.
    let event_closed = Arc::new(Mutex::new(false));
    let output_closed = Arc::clone(&event_closed);
    let exit_closed = event_closed;
    // UTF-8 boundary safety is enforced by `drain_detached_output` in
    // pty_runner per-source (separate buffers for stdout and stderr in
    // stream mode), so each chunk we receive here is already valid
    // UTF-8. We just decode and record. Lossy decode is a defensive
    // fallback that should never trigger.
    pty_runner::DetachedPtyObserver {
        on_output: Box::new(move |chunk| {
            if chunk.is_empty() {
                return;
            }
            let text = String::from_utf8(chunk)
                .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned());
            let closed = output_closed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *closed {
                eprintln!(
                    "coven daemon: discarded output observed after exit barrier for a session"
                );
                return;
            }
            if let Some(writer) = output_writer.as_ref() {
                match writer.record_output(&output_session_id, text) {
                    Ok(true) => {}
                    Ok(false) => eprintln!(
                        "coven daemon: event writer is pressured; raw output was rejected"
                    ),
                    Err(error) => eprintln!(
                        "coven daemon: event writer failed while recording output: {error:#}"
                    ),
                }
            }
        }),
        on_exit: Box::new(move |result| {
            let mut closed = exit_closed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *closed = true;
            let registration = cleanup
                .as_ref()
                .map(|cleanup| Arc::clone(&cleanup.registration));
            // Output is closed under the observer lock. Signal before taking
            // event_order because Stop holds it until the kill record commits.
            #[cfg(any(windows, test))]
            if let Some(tx) = registration.as_ref().and_then(|r| r.pty_drained.get()) {
                let _ = tx.send(());
            }
            let _event_order = registration.as_ref().map(|registration| {
                registration
                    .event_order
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
            });
            if let Some(cleanup) = cleanup {
                cleanup.mark_exited();
            }
            if let Some(writer) = exit_writer.as_ref() {
                if let Err(error) = writer.record_exit(&exit_session_id, result) {
                    eprintln!("coven daemon: failed to persist exit: {error:#}");
                }
            }
            drop(closed);
        }),
    }
}

#[cfg(test)]
fn record_session_exit(
    coven_home: &Path,
    session_id: &str,
    result: pty_runner::PtyRunResult,
) -> Result<()> {
    crate::event_writer::EventWriter::start(coven_home.to_path_buf())?
        .record_exit(session_id, result)
}

#[cfg(test)]
fn record_session_event(
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    crate::event_writer::EventWriter::start(coven_home.to_path_buf())?
        .record(session_id, kind, payload)
}

pub fn daemon_status_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon.json")
}

pub fn daemon_socket_path(coven_home: &Path) -> PathBuf {
    coven_home.join("coven.sock")
}

/// Half-closes a request on the daemon socket once all of its bytes are
/// written.
///
/// The daemon answers as soon as it has read the request line, the headers and
/// the declared body, then closes the connection without waiting for this
/// half-close. When that close lands first, macOS fails `shutdown` with
/// `ENOTCONN` (Linux reports success), although the whole response is still
/// queued for reading. `NotConnected` here therefore means the daemon already
/// finished: return `Ok` and let reading the response decide the outcome. A
/// daemon that closed without answering still fails there, with an empty
/// response. Every other error is returned unchanged (coven#1641).
#[cfg(unix)]
pub(crate) fn finish_daemon_request(
    stream: &std::os::unix::net::UnixStream,
) -> std::io::Result<()> {
    match stream.shutdown(std::net::Shutdown::Write) {
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
        result => result,
    }
}

/// `(length, limit)` in bytes when the daemon socket for `coven_home` is too
/// long to bind: `sun_path` must hold the path and its NUL terminator (103
/// usable bytes on macOS, 107 on Linux). Always `None` where the daemon
/// listens on a named pipe. Pass the canonical home, since that is the path
/// the daemon binds (coven#1345).
pub(crate) fn socket_path_overflow(coven_home: &Path) -> Option<(usize, usize)> {
    #[cfg(unix)]
    {
        let length = daemon_socket_path(coven_home).as_os_str().as_bytes().len();
        let limit = std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path)
            - 1;
        (length > limit).then_some((length, limit))
    }
    #[cfg(not(unix))]
    {
        let _ = coven_home;
        None
    }
}

/// Refuses a home whose socket cannot be bound, naming the path and the
/// limit, before a daemon is spawned to fail where nobody sees its error.
fn ensure_socket_path_fits(coven_home: &Path) -> Result<()> {
    if let Some((length, limit)) = socket_path_overflow(coven_home) {
        anyhow::bail!(
            "Coven daemon socket path {} is {length} bytes, but Unix sockets on this platform \
             allow at most {limit}; set COVEN_HOME to a shorter directory (symlinks are \
             resolved first)",
            daemon_socket_path(coven_home).display()
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonIpcPlatform {
    // Each variant is constructed only under its own cfg and in tests; the
    // enum keeps the pipe-vs-socket rule exercised on every platform.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix,
    #[cfg_attr(not(windows), allow(dead_code))]
    Windows,
}

fn daemon_windows_pipe_name(coven_home: &Path) -> Result<String> {
    #[cfg(windows)]
    {
        coven_client::owner_only_windows_pipe_name(coven_home).map_err(anyhow::Error::new)
    }
    #[cfg(not(windows))]
    {
        let _ = coven_home;
        anyhow::bail!("Windows daemon pipe identity is unavailable on this platform")
    }
}

fn daemon_startup_status_socket_for_platform(
    coven_home: &Path,
    platform: DaemonIpcPlatform,
) -> Result<String> {
    Ok(match platform {
        DaemonIpcPlatform::Unix => daemon_socket_path(coven_home)
            .to_str()
            .context(
                "canonical Coven daemon socket is not valid UTF-8; daemon status JSON requires \
                 UTF-8 paths",
            )?
            .to_owned(),
        DaemonIpcPlatform::Windows => daemon_windows_pipe_name(coven_home)?,
    })
}

fn daemon_startup_status_socket(coven_home: &Path) -> Result<String> {
    #[cfg(windows)]
    {
        daemon_startup_status_socket_for_platform(coven_home, DaemonIpcPlatform::Windows)
    }
    #[cfg(not(windows))]
    {
        daemon_startup_status_socket_for_platform(coven_home, DaemonIpcPlatform::Unix)
    }
}

// Fail closed when daemon state already exists but is owned by a different
// user: a path we do not own could have been planted by another local user to
// capture the socket, status, or SQLite ledger. See docs/AUTH.md
// "Current hardening gap" — COVEN_HOME and the socket must be owned by the
// current user. Kept pure (uid passed in) so the refusal is unit-testable
// without a root-owned fixture.
#[cfg(unix)]
fn check_owned_by_current_user(path: &Path, owner_uid: u32, euid: u32) -> Result<()> {
    if owner_uid != euid {
        anyhow::bail!(
            "refusing to use {}: it is owned by uid {owner_uid}, not the current user (uid {euid})",
            path.display()
        );
    }
    Ok(())
}

const COVEN_HOME_RECOVERY: &str = "Check COVEN_HOME and access to its parent directory. Keep existing files in place. \
    For a separate profile, set COVEN_HOME to a new private directory you own and retry `coven doctor`.";

#[cfg(unix)]
pub(crate) fn ensure_private_coven_home(coven_home: &Path) -> Result<()> {
    // Fail closed if the home already exists as a symlink: following it would
    // let anyone able to plant the link redirect daemon state (socket, status,
    // SQLite ledger) outside the trusted directory. See docs/AUTH.md
    // "Current hardening gap".
    if let Ok(metadata) = std::fs::symlink_metadata(coven_home) {
        if metadata.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to use Coven home {}: path is a symlink. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            );
        }
        // SAFETY: geteuid() only reads the calling process's effective uid and
        // cannot fail.
        check_owned_by_current_user(coven_home, metadata.uid(), unsafe { libc::geteuid() })?;
    }
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home).with_context(|| {
            format!(
                "failed to create Coven home {}. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            )
        })?;
    }
    std::fs::set_permissions(coven_home, std::fs::Permissions::from_mode(0o700)).with_context(
        || {
            format!(
                "failed to set Coven home permissions {}",
                coven_home.display()
            )
        },
    )?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn ensure_private_coven_home(coven_home: &Path) -> Result<()> {
    #[cfg(windows)]
    if let Ok(metadata) = std::fs::symlink_metadata(coven_home) {
        if metadata.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to use Coven home {}: path is a symlink. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            );
        }
    }
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home).with_context(|| {
            format!(
                "failed to create Coven home {}. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            )
        })?;
    }
    #[cfg(windows)]
    set_windows_owner_only_directory_security(coven_home)?;
    Ok(())
}

#[cfg(any(windows, test))]
const WINDOWS_OWNER_ONLY_DIRECTORY_DACL_SDDL: &str = "D:P(A;OICI;GA;;;OW)";

#[cfg(windows)]
fn set_windows_owner_only_directory_security(path: &Path) -> Result<()> {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let descriptor_sddl: Vec<u16> = OsStr::new(WINDOWS_OWNER_ONLY_DIRECTORY_DACL_SDDL)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor_sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
    } {
        return Err(std::io::Error::last_os_error())
            .context("failed to build owner-only Windows security descriptor");
    }
    let _descriptor = WindowsLocalAllocation(descriptor);
    let mut dacl_present = 0;
    let mut dacl = ptr::null_mut();
    let mut dacl_defaulted = 0;
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        ) == 0
    } || dacl_present == 0
        || dacl.is_null()
    {
        anyhow::bail!("owner-only Windows security descriptor did not contain a DACL");
    }

    let owner = current_windows_user_sid()?;
    let path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner.as_ptr(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != 0 {
        anyhow::bail!("failed to set owner-only security on Coven path: Windows error {status}");
    }
    Ok(())
}

#[cfg(any(windows, test))]
struct WindowsTokenBuffer {
    words: Vec<usize>,
}

#[cfg(any(windows, test))]
impl WindowsTokenBuffer {
    fn new(byte_len: usize) -> Self {
        let word_len = byte_len.max(1).div_ceil(std::mem::size_of::<usize>());
        Self {
            words: vec![0; word_len],
        }
    }

    fn as_mut_ptr(&mut self) -> *mut std::ffi::c_void {
        self.words.as_mut_ptr().cast()
    }

    #[cfg(windows)]
    fn as_ptr(&self) -> *const std::ffi::c_void {
        self.words.as_ptr().cast()
    }

    fn byte_capacity(&self) -> usize {
        self.words.len() * std::mem::size_of::<usize>()
    }
}

#[cfg(windows)]
const _: () = assert!(
    std::mem::align_of::<usize>()
        >= std::mem::align_of::<windows_sys::Win32::Security::TOKEN_USER>()
);

#[cfg(windows)]
struct WindowsSid(WindowsTokenBuffer);

#[cfg(windows)]
impl WindowsSid {
    fn as_ptr(&self) -> windows_sys::Win32::Security::PSID {
        self.0.as_ptr().cast_mut()
    }

    fn to_sddl_string(&self) -> Result<String> {
        use std::ptr;
        use widestring::U16CStr;
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

        let mut string_sid = ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(self.as_ptr(), &mut string_sid) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to serialize current Windows user SID");
        }
        let _string_sid = WindowsLocalAllocation(string_sid.cast());
        unsafe { U16CStr::from_ptr_str(string_sid) }
            .to_string()
            .context("current Windows user SID was not valid UTF-16")
    }
}

#[cfg(windows)]
fn current_windows_user_sid() -> Result<WindowsSid> {
    use std::{mem::size_of, ptr};
    use windows_sys::Win32::{
        Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER},
        Security::{
            CopySid, GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut process_token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut process_token) == 0 } {
        return Err(std::io::Error::last_os_error())
            .context("failed to inspect current Windows user");
    }
    let _token = WindowsHandle(process_token);
    let mut bytes = 0;
    let initial =
        unsafe { GetTokenInformation(process_token, TokenUser, ptr::null_mut(), 0, &mut bytes) };
    if initial != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || bytes == 0 {
        anyhow::bail!("failed to size current Windows user token");
    }
    let mut buffer = WindowsTokenBuffer::new(bytes as usize);
    if unsafe {
        GetTokenInformation(
            process_token,
            TokenUser,
            buffer.as_mut_ptr(),
            bytes,
            &mut bytes,
        ) == 0
    } {
        return Err(std::io::Error::last_os_error())
            .context("failed to read current Windows user token");
    }
    if (bytes as usize) < size_of::<TOKEN_USER>() || bytes as usize > buffer.byte_capacity() {
        anyhow::bail!("current Windows user token returned an invalid size");
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    if user.User.Sid.is_null() {
        anyhow::bail!("current Windows user token had no SID");
    }
    let length = unsafe { GetLengthSid(user.User.Sid) } as usize;
    if length == 0 {
        anyhow::bail!("current Windows user token had an invalid SID");
    }
    let mut sid = WindowsTokenBuffer::new(length);
    if unsafe { CopySid(length as u32, sid.as_mut_ptr(), user.User.Sid) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to copy current Windows user SID");
    }
    Ok(WindowsSid(sid))
}

#[cfg(windows)]
struct WindowsHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for WindowsHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
struct WindowsLocalAllocation(*mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for WindowsLocalAllocation {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(self.0);
        }
    }
}

pub fn background_server_spec(
    current_exe: &Path,
    coven_home: &Path,
    started_at: &str,
) -> DaemonSpawnSpec {
    DaemonSpawnSpec {
        program: current_exe.to_path_buf(),
        args: vec![
            "daemon".to_string(),
            "serve".to_string(),
            "--managed-started-at".to_string(),
            started_at.to_owned(),
        ],
        coven_home: coven_home.to_path_buf(),
    }
}

#[cfg(not(windows))]
pub fn start_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<DaemonStatus> {
    prevent_background_server_stdio_handle_leaks()?;
    start_background_server_with_spawn(coven_home, current_exe, started_at, |spec| {
        background_server_command(spec)
            .spawn()
            .map(|child| child.id())
            .with_context(|| format!("failed to start Coven daemon {}", spec.program.display()))
    })
}

fn start_background_server_with_spawn(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    spawn: impl FnOnce(&DaemonSpawnSpec) -> Result<u32>,
) -> Result<DaemonStatus> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    ensure_socket_path_fits(&coven_home)?;
    let spec = background_server_spec(current_exe, &coven_home, &started_at);
    let pid = spawn(&spec)?;
    Ok(DaemonStatus {
        pid,
        started_at,
        socket: daemon_startup_status_socket(&coven_home)?,
        process_creation_time: None,
    })
}

#[cfg(windows)]
fn prevent_background_server_stdio_handle_leaks() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };

    // `CreateProcessW(..., bInheritHandles=TRUE, ...)` inherits every handle
    // still marked inheritable in the launcher, not only the null std handles
    // Rust creates for the detached `daemon serve` child. When `daemon start`
    // itself was launched with captured stdout/stderr, those inherited capture
    // handles otherwise stay open for the daemon's lifetime and the caller
    // never observes pipe EOF/Child `close` after the launcher exits.
    //
    // Clearing HANDLE_FLAG_INHERIT does not close these handles or prevent the
    // launcher from writing its normal diagnostics. Rust creates inheritable
    // duplicates for any later child whose stdio is intentionally inherited;
    // the daemon child below receives its own null std handles.
    for (label, stream) in [
        ("stdin", STD_INPUT_HANDLE),
        ("stdout", STD_OUTPUT_HANDLE),
        ("stderr", STD_ERROR_HANDLE),
    ] {
        let handle = unsafe { GetStdHandle(stream) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("failed to prevent inherited {label} from leaking into Coven daemon")
            });
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn prevent_background_server_stdio_handle_leaks() -> Result<()> {
    Ok(())
}

fn background_server_command(spec: &DaemonSpawnSpec) -> Command {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env("COVEN_HOME", &spec.coven_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_background_server_command(&mut command);
    command
}

#[cfg(windows)]
fn configure_background_server_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(windows_daemon_creation_flags());
}

#[cfg(not(windows))]
fn configure_background_server_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // `Command` gives the daemon null standard streams, but on Unix every
    // other descriptor the caller of `daemon start` left inheritable would
    // follow it into `daemon serve` and stay open for the daemon's lifetime.
    // A caller's pipe or FIFO then never reaches end of file for its reader
    // (#1806). This is the Unix counterpart of the Windows handle-inherit
    // clearing above. The daemon keeps only the descriptors it opens itself.
    //
    // SAFETY: the hook runs in the forked child before exec and only calls
    // async-signal-safe functions; it allocates nothing and takes no locks.
    unsafe {
        command.pre_exec(|| mark_inherited_descriptors_close_on_exec(3));
    }
}

/// Marks every descriptor at or above `from` close-on-exec, so it closes at
/// `execve` instead of reaching the new program. Marking rather than closing
/// leaves std's own close-on-exec exec-status pipe untouched. An error on a
/// descriptor that is open is returned, so `pre_exec` fails the spawn rather
/// than exec with that descriptor still inheritable. Only async-signal-safe
/// calls and no allocation, for use from `pre_exec`.
#[cfg(not(windows))]
fn mark_inherited_descriptors_close_on_exec(from: libc::c_int) -> std::io::Result<()> {
    // SAFETY: getdtablesize only reads this process's descriptor limit.
    let limit = unsafe { libc::getdtablesize() };
    for fd in from..limit {
        mark_close_on_exec(fd)?;
    }
    Ok(())
}

/// Marks one descriptor close-on-exec, retrying an interrupted call. A
/// descriptor that is not open (`EBADF`) has nothing to inherit and is left
/// alone; any other failure is returned.
#[cfg(not(windows))]
fn mark_close_on_exec(fd: libc::c_int) -> std::io::Result<()> {
    let flags = loop {
        // SAFETY: F_GETFD only reads this process's descriptor table.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 {
            break flags;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EBADF) => return Ok(()),
            _ => return Err(error),
        }
    };
    if flags & libc::FD_CLOEXEC != 0 {
        return Ok(());
    }
    loop {
        // SAFETY: F_SETFD only changes this descriptor's flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

#[cfg(all(test, not(windows)))]
mod close_on_exec_tests {
    use super::mark_close_on_exec;

    fn descriptor_flags(fd: libc::c_int) -> libc::c_int {
        // SAFETY: F_GETFD only reads this process's descriptor table.
        unsafe { libc::fcntl(fd, libc::F_GETFD) }
    }

    #[test]
    fn marks_an_inheritable_descriptor_close_on_exec() {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        for fd in fds {
            assert_eq!(descriptor_flags(fd) & libc::FD_CLOEXEC, 0, "fd {fd}");
            mark_close_on_exec(fd).unwrap();
            assert_ne!(descriptor_flags(fd) & libc::FD_CLOEXEC, 0, "fd {fd}");
            // Already marked: unchanged and still Ok.
            mark_close_on_exec(fd).unwrap();
            // SAFETY: this test owns the descriptor and closes it once.
            unsafe { libc::close(fd) };
        }
    }

    #[test]
    fn skips_a_descriptor_that_is_not_open() {
        // Far past any descriptor this process can hold, so F_GETFD fails
        // with EBADF. A just-closed number is not used: a concurrent test
        // could reuse it, and this call would then mark that test's
        // descriptor.
        mark_close_on_exec(1 << 20).unwrap();
    }
}

#[cfg(windows)]
fn windows_daemon_creation_flags() -> u32 {
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

    DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
}

pub fn ensure_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<DaemonStatus> {
    let deadline = LifecycleOperation::Start.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    let status = ensure_background_server_with_controllers_until(
        &coven_home,
        current_exe,
        started_at,
        &SystemDaemonStopController,
        &SystemDaemonStartController::default(),
        deadline,
    )?;
    #[cfg(unix)]
    run_optional_lifecycle_diagnostic(deadline, move |deadline| {
        report_unreachable_duplicate_daemons(coven_home, status.pid, deadline);
    });
    Ok(status)
}

pub(crate) fn daemon_lifecycle_lock_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon.lock")
}

#[cfg(unix)]
fn report_unreachable_duplicate_daemons(coven_home: PathBuf, active_pid: u32, deadline: Instant) {
    use sysinfo::{ProcessesToUpdate, RefreshKind, System};

    let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        optional_diagnostic_test_delay();
        if Instant::now() >= deadline {
            let _ = finished_tx.send(());
            return;
        }
        let Ok(mut sys) = System::new_with_specifics(RefreshKind::nothing()) else {
            return;
        };
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            duplicate_daemon_scan_refresh_kind(),
        );
        for (pid, process) in sys.processes() {
            if Instant::now() >= deadline {
                return;
            }
            if process_is_unreachable_duplicate_daemon_candidate(
                pid.as_u32(),
                active_pid,
                process.thread_kind(),
                process.cmd(),
                process.environ(),
                &coven_home,
            ) {
                append_daemon_recovery_log(
                    &coven_home,
                    &format!(
                        "preserved unreachable duplicate daemon pid={} active_pid={}: no authenticated lifecycle connection",
                        pid.as_u32(),
                        active_pid
                    ),
                );
            }
        }
        let _ = finished_tx.send(());
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        let _ = finished_rx.recv_timeout(remaining);
    }
}

/// Exactly what [`process_is_unreachable_duplicate_daemon_candidate`] reads:
/// each process's command line and environment. A full `refresh_all()` also
/// gathers CPU, memory, disk and user data for every process and took ~1 s
/// on a ~1,300-process macOS host, against ~20 ms for this (coven#1847).
#[cfg(unix)]
fn duplicate_daemon_scan_refresh_kind() -> sysinfo::ProcessRefreshKind {
    use sysinfo::{ProcessRefreshKind, UpdateKind};

    ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_environ(UpdateKind::Always)
}

/// Upper bound on the time an optional diagnostic may run while a lifecycle
/// command holds the daemon lifecycle lock.
///
/// The lock is held until the command returns, so any time spent here is
/// charged to every concurrent lifecycle command waiting for the lock. Bounded
/// only by the caller's own deadline, a slow scan could hold the lock right up
/// to that deadline and leave a concurrent `daemon start` with no budget even
/// though the daemon it asked for is running (coven#1847).
#[cfg(unix)]
const OPTIONAL_DIAGNOSTIC_BUDGET: Duration = Duration::from_millis(250);

#[cfg(unix)]
fn optional_diagnostic_deadline(deadline: LifecycleDeadline, now: Instant) -> Instant {
    deadline.instant.min(now + OPTIONAL_DIAGNOSTIC_BUDGET)
}

#[cfg(unix)]
fn run_optional_lifecycle_diagnostic(
    deadline: LifecycleDeadline,
    diagnostic: impl FnOnce(Instant),
) {
    if deadline
        .remaining("running optional daemon diagnostics")
        .is_ok()
    {
        diagnostic(optional_diagnostic_deadline(deadline, Instant::now()));
    }
}

#[cfg(all(unix, test))]
static OPTIONAL_DIAGNOSTIC_DELAY_MILLIS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
fn optional_diagnostic_test_delay() {
    #[cfg(test)]
    {
        // Poll rather than sleep once, so a test's reset ends the injected
        // delay instead of leaving a detached worker asleep past its test.
        let delay = OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.load(std::sync::atomic::Ordering::SeqCst);
        let until = Instant::now() + Duration::from_millis(delay);
        while Instant::now() < until
            && OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.load(std::sync::atomic::Ordering::SeqCst) != 0
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(unix)]
fn process_is_unreachable_duplicate_daemon_candidate(
    pid: u32,
    active_pid: u32,
    thread_kind: Option<sysinfo::ThreadKind>,
    cmd: &[std::ffi::OsString],
    environ: &[std::ffi::OsString],
    coven_home: &Path,
) -> bool {
    pid != active_pid
        && thread_kind.is_none()
        && process_is_coven_daemon_serve(cmd)
        && process_coven_home_matches(environ, coven_home)
}

#[cfg(unix)]
fn process_is_coven_daemon_serve(cmd: &[std::ffi::OsString]) -> bool {
    cmd.windows(2)
        .any(|pair| pair[0].as_os_str() == "daemon" && pair[1].as_os_str() == "serve")
}

#[cfg(unix)]
fn process_coven_home_matches(environ: &[std::ffi::OsString], coven_home: &Path) -> bool {
    environ.iter().any(|entry| {
        let bytes = entry.as_os_str().as_bytes();
        bytes
            .strip_prefix(b"COVEN_HOME=")
            .is_some_and(|value| value == coven_home.as_os_str().as_bytes())
    })
}

struct DaemonLifecycleLock {
    file: std::fs::File,
}

impl Drop for DaemonLifecycleLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

fn acquire_daemon_lifecycle_lock(coven_home: &Path) -> Result<DaemonLifecycleLock> {
    ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file(&lock_path).with_context(|| {
        format!(
            "failed to open daemon lifecycle lock {}",
            lock_path.display()
        )
    })?;
    file.lock_exclusive()
        .with_context(|| format!("failed to lock daemon lifecycle {}", lock_path.display()))?;
    Ok(DaemonLifecycleLock { file })
}

fn acquire_daemon_lifecycle_lock_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<DaemonLifecycleLock> {
    ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file(&lock_path).with_context(|| {
        format!(
            "failed to open daemon lifecycle lock {}",
            lock_path.display()
        )
    })?;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(DaemonLifecycleLock { file }),
            Err(error) if crate::state_lock::is_lock_contended(&error) => {
                let remaining = deadline.remaining("waiting for Coven daemon lifecycle lock")?;
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to lock daemon lifecycle {}", lock_path.display())
                })
            }
        }
    }
}

fn try_acquire_daemon_lifecycle_lock_in(
    coven_home: &Path,
    home_dir: &cap_std::fs::Dir,
) -> Result<Option<DaemonLifecycleLock>> {
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file_in(home_dir, "daemon.lock", &lock_path)
        .with_context(|| {
            format!(
                "failed to open daemon lifecycle lock {}",
                lock_path.display()
            )
        })?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(DaemonLifecycleLock { file })),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("failed to lock daemon lifecycle {}", lock_path.display())),
    }
}

pub fn recover_orphaned_sessions(coven_home: &Path, updated_at: &str) -> Result<usize> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    crate::store::mark_running_sessions_orphaned(&conn, updated_at)
}

/// Remove the scoped read channel directories a previous daemon left behind.
/// Each holds an MCP configuration with a token, and no channel survives its
/// daemon, so none of them can be in use. Never fatal to startup.
#[cfg(unix)]
pub(crate) fn recover_stale_scoped_read_channels(coven_home: &Path) {
    use crate::automations::scoped_read::channel;
    match channel::sweep_stale(&channel::runtime_dir(coven_home)) {
        Ok(0) => {}
        Ok(removed) => append_daemon_recovery_log(
            coven_home,
            &format!("removed {removed} stale scoped read channel(s)"),
        ),
        Err(error) => append_daemon_recovery_log(
            coven_home,
            &format!("could not sweep stale scoped read channels: {error:#}"),
        ),
    }
}

/// Remove the scoped launch folders a previous daemon left in the system's
/// temporary folder (#1607). Each can hold the harness's transcripts. Only a
/// folder positively identified as this home's, with no live owner, is
/// removed, within a bounded budget; anything else is retained and counted.
/// Never fatal to startup.
#[cfg(unix)]
pub(crate) fn recover_stale_scoped_launch_folders(coven_home: &Path) {
    use crate::automations::scoped_read::launch_reaper;
    match launch_reaper::reap_stale(coven_home) {
        Ok(report) if report.is_quiet() => {}
        Ok(report) => append_daemon_recovery_log(coven_home, &report.to_string()),
        Err(error) => append_daemon_recovery_log(
            coven_home,
            &format!("could not sweep stale scoped launch folders: {error:#}"),
        ),
    }
}

/// Unmount AFS mounts whose owning daemon is gone (DESIGN.md §7).
///
/// Never fatal to startup. A mount we cannot reclaim is a stale mount point,
/// which is untidy; refusing to boot over it would take the whole daemon down
/// for a session nobody asked about. Deltas are left alone either way —
/// unreviewed work is not garbage.
fn recover_orphaned_afs_mounts(coven_home: &Path) {
    let reclaimed = crate::afs_mount::sweep_orphans(coven_home);
    if !reclaimed.is_empty() {
        append_daemon_recovery_log(
            coven_home,
            &format!("unmounted orphaned afs sessions: {}", reclaimed.join(", ")),
        );
    }
}

/// TTL before a `created` row with no live owner is declared dead (#342).
/// Generous on purpose: `coven run` writes the store directly, so a launch
/// can be legitimately mid-registration while the daemon boots or serves —
/// so the sweep checks direct ownership in addition to age.
pub const STALE_CREATED_TTL_SECS: i64 = 600;

/// Companion to [`recover_orphaned_sessions`] for the other unowned state:
/// rows a dead `coven run` left in `created` (registered, never launched —
/// fork exhaustion, missing adapter, crash). Nothing owns such a row, so no
/// exit path will ever fail it. A live direct owner still wins after the TTL.
pub fn recover_stale_created_sessions(coven_home: &Path, updated_at: &str) -> Result<usize> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    let cutoff =
        (UtcTime::now() - jiff::SignedDuration::from_secs(STALE_CREATED_TTL_SECS)).nanos_z();
    crate::store::mark_stale_created_sessions_failed(&conn, &cutoff, updated_at)
}

pub fn write_status(coven_home: &Path, status: &DaemonStatus) -> Result<()> {
    #[cfg(windows)]
    {
        write_windows_status(
            coven_home,
            status,
            std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR"),
            std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID"),
            std::env::var_os("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT"),
        )
    }
    #[cfg(not(windows))]
    {
        ensure_private_coven_home(coven_home)?;
        let json =
            serde_json::to_string_pretty(status).context("failed to serialize daemon status")?;
        let status_path = daemon_status_path(coven_home);
        std::fs::write(&status_path, format!("{json}\n"))
            .context("failed to write daemon status")?;
        #[cfg(unix)]
        std::fs::set_permissions(&status_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "failed to set daemon status permissions {}",
                    status_path.display()
                )
            })?;
        Ok(())
    }
}

#[cfg(windows)]
fn write_windows_status(
    coven_home: &Path,
    status: &DaemonStatus,
    configured_staging_directory: Option<std::ffi::OsString>,
    configured_supervisor_sid: Option<std::ffi::OsString>,
    configured_bootstrap_root: Option<std::ffi::OsString>,
) -> Result<()> {
    let staging_directory =
        resolve_windows_status_staging_directory(coven_home, configured_staging_directory)?;
    if windows_status_write_requires_private_home(coven_home, &staging_directory) {
        ensure_private_coven_home(coven_home)?;
    } else {
        validate_windows_external_status_configuration(
            coven_home,
            &staging_directory,
            configured_supervisor_sid,
            configured_bootstrap_root,
        )?;
    }
    let json = serde_json::to_string_pretty(status).context("failed to serialize daemon status")?;
    coven_client::write_owner_only_windows_daemon_status_with_staging(
        coven_home,
        &staging_directory,
        json.as_bytes(),
    )
    .map_err(anyhow::Error::new)
}

#[cfg(any(windows, test))]
fn is_windows_access_allowed_ace_type(ace_type: u8) -> bool {
    ace_type == 0
}

#[cfg(any(windows, test))]
fn same_windows_volume_name(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(windows)]
fn windows_volume_name(path: &Path) -> Result<std::ffi::OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };

    const MAX_WINDOWS_PATH_CHARS: usize = 32_768;
    let encoded: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut mount_point = vec![0_u16; MAX_WINDOWS_PATH_CHARS];
    if unsafe {
        GetVolumePathNameW(
            encoded.as_ptr(),
            mount_point.as_mut_ptr(),
            mount_point.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to resolve volume for {}", path.display()));
    }
    let mount_point_length = mount_point
        .iter()
        .position(|value| *value == 0)
        .context("Windows volume mount point was not terminated")?;
    mount_point.truncate(mount_point_length + 1);
    let mut volume_name = vec![0_u16; MAX_WINDOWS_PATH_CHARS];
    if unsafe {
        GetVolumeNameForVolumeMountPointW(
            mount_point.as_ptr(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to identify volume for {}", path.display()));
    }
    let volume_name_length = volume_name
        .iter()
        .position(|value| *value == 0)
        .context("Windows volume name was not terminated")?;
    Ok(std::ffi::OsString::from_wide(
        &volume_name[..volume_name_length],
    ))
}

#[cfg(windows)]
fn ensure_same_windows_status_volume(coven_home: &Path, staging_directory: &Path) -> Result<()> {
    let home_volume = windows_volume_name(coven_home)?;
    let staging_volume = windows_volume_name(staging_directory)?;
    if !same_windows_volume_name(&home_volume, &staging_volume) {
        anyhow::bail!("COVEN_WINDOWS_STATUS_STAGING_DIR must be on the same volume as COVEN_HOME");
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn windows_status_write_requires_private_home(coven_home: &Path, staging_directory: &Path) -> bool {
    if coven_home == staging_directory {
        return true;
    }
    #[cfg(windows)]
    {
        match (
            std::fs::canonicalize(coven_home),
            std::fs::canonicalize(staging_directory),
        ) {
            (Ok(coven_home), Ok(staging_directory)) => coven_home == staging_directory,
            _ => false,
        }
    }
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
fn resolve_windows_status_staging_directory(
    coven_home: &Path,
    configured: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return Ok(coven_home.to_path_buf());
    };
    let staging_directory = PathBuf::from(configured);
    if !staging_directory.is_absolute() {
        anyhow::bail!("COVEN_WINDOWS_STATUS_STAGING_DIR must be absolute");
    }
    Ok(staging_directory)
}

pub(crate) fn ensure_windows_supervised_or_private_coven_home(coven_home: &Path) -> Result<()> {
    #[cfg(windows)]
    if std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR").is_some() {
        validate_windows_external_status_environment(coven_home)?;
        return Ok(());
    }
    ensure_private_coven_home(coven_home)
}

#[cfg(windows)]
fn validate_windows_external_status_environment(coven_home: &Path) -> Result<PathBuf> {
    let staging_directory = resolve_windows_status_staging_directory(
        coven_home,
        std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR"),
    )?;
    if windows_status_write_requires_private_home(coven_home, &staging_directory) {
        ensure_private_coven_home(coven_home)?;
        return Ok(staging_directory);
    }
    validate_windows_external_status_configuration(
        coven_home,
        &staging_directory,
        std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID"),
        std::env::var_os("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT"),
    )?;
    Ok(staging_directory)
}

#[cfg(windows)]
fn validate_windows_external_status_configuration(
    coven_home: &Path,
    staging_directory: &Path,
    configured_supervisor_sid: Option<std::ffi::OsString>,
    configured_bootstrap_root: Option<std::ffi::OsString>,
) -> Result<()> {
    ensure_same_windows_status_volume(coven_home, staging_directory)?;
    let supervisor_sid = configured_supervisor_sid
        .filter(|value| !value.is_empty())
        .context("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID is required with external staging")?;
    let bootstrap_root = configured_bootstrap_root
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT is required with external staging")?;
    validate_windows_supervised_status_directory(&bootstrap_root, &supervisor_sid, false, true)?;
    let bootstrap_root = std::fs::canonicalize(&bootstrap_root)
        .context("failed to resolve supervised Windows bootstrap root")?;
    for (label, path) in [
        ("COVEN_HOME", coven_home),
        ("COVEN_WINDOWS_STATUS_STAGING_DIR", staging_directory),
    ] {
        let path = std::fs::canonicalize(path)
            .with_context(|| format!("failed to resolve supervised {label}"))?;
        if !path.starts_with(&bootstrap_root) || path == bootstrap_root {
            anyhow::bail!("{label} must be contained below OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT");
        }
    }
    validate_windows_supervised_status_directory(coven_home, &supervisor_sid, false, false)?;
    validate_windows_supervised_status_directory(staging_directory, &supervisor_sid, true, true)?;
    Ok(())
}

#[cfg(windows)]
fn validate_windows_supervised_status_directory(
    path: &Path,
    supervisor_sid: &std::ffi::OsStr,
    staging: bool,
    require_protected: bool,
) -> Result<()> {
    use std::{mem::size_of, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Security::{
        AclSizeInformation,
        Authorization::{ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
        EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl, ACCESS_ALLOWED_ACE,
        ACE_HEADER, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        SE_DACL_PROTECTED,
    };

    let metadata = std::fs::symlink_metadata(path).with_context(|| {
        format!(
            "failed to inspect supervised status directory {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to use supervised status directory {}: path is not a real directory",
            path.display()
        );
    }
    let encoded: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut owner = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            encoded.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        anyhow::bail!(
            "failed to inspect supervised status directory security {}: Windows error {status}",
            path.display()
        );
    }
    let _descriptor = WindowsLocalAllocation(descriptor);
    let current = current_windows_user_sid()?;
    if owner.is_null() || dacl.is_null() || unsafe { EqualSid(owner, current.as_ptr()) } == 0 {
        anyhow::bail!(
            "refusing to use supervised status directory {}: owner or DACL is not trusted",
            path.display()
        );
    }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to inspect supervised status directory DACL control");
    }
    let protected = control & SE_DACL_PROTECTED != 0;
    if require_protected && !protected {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL is not protected",
            path.display()
        );
    }
    if !protected {
        let parent = path
            .parent()
            .context("inherited supervised status directory has no parent security boundary")?;
        if parent == path {
            anyhow::bail!("inherited supervised status directory reached its filesystem root");
        }
        validate_windows_supervised_status_directory(parent, supervisor_sid, false, false)?;
    }

    let convert_sid = |value: &std::ffi::OsStr, label: &str| -> Result<WindowsLocalAllocation> {
        let encoded: Vec<u16> = value.encode_wide().chain(std::iter::once(0)).collect();
        let mut sid = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(encoded.as_ptr(), &mut sid) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to parse {label} SID"));
        }
        Ok(WindowsLocalAllocation(sid))
    };
    let system = convert_sid(std::ffi::OsStr::new("S-1-5-18"), "SYSTEM")?;
    let administrators = convert_sid(std::ffi::OsStr::new("S-1-5-32-544"), "Administrators")?;
    let supervisor = convert_sid(supervisor_sid, "status supervisor")?;
    let owner_rights = convert_sid(std::ffi::OsStr::new("S-1-3-4"), "Owner Rights")?;
    const DIRECTORY_FLAGS: u8 = 0x01 | 0x02;
    const CHILD_FILE_ONLY_FLAGS: u8 = 0x01 | 0x08;
    const INHERITED_ACE: u8 = 0x10;
    const FILE_ALL_ACCESS: u32 = 0x001f01ff;
    const FILE_MODIFY_ACCESS: u32 = 0x001301bf;
    const READ_CONTROL: u32 = 0x00020000;
    let directory_flags = DIRECTORY_FLAGS | if protected { 0 } else { INHERITED_ACE };
    let mut expected = vec![
        (system.0, FILE_ALL_ACCESS, directory_flags, false),
        (administrators.0, FILE_ALL_ACCESS, directory_flags, false),
        (supervisor.0, FILE_ALL_ACCESS, directory_flags, false),
        (
            current.as_ptr().cast(),
            FILE_MODIFY_ACCESS,
            directory_flags,
            false,
        ),
        (owner_rights.0, READ_CONTROL, directory_flags, false),
    ];
    if staging {
        expected.push((
            current.as_ptr().cast(),
            FILE_ALL_ACCESS,
            CHILD_FILE_ONLY_FLAGS,
            false,
        ));
    }
    let mut acl = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut acl as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
        || acl.AceCount as usize != expected.len()
    {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL entry count is not exact",
            path.display()
        );
    }
    for index in 0..acl.AceCount {
        let mut entry = std::ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut entry) } == 0 || entry.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("failed to inspect supervised status directory DACL");
        }
        let header = unsafe { &*entry.cast::<ACE_HEADER>() };
        if !is_windows_access_allowed_ace_type(header.AceType)
            || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            anyhow::bail!(
                "refusing to use supervised status directory {}: DACL entry is not allow-only",
                path.display()
            );
        }
        let ace = unsafe { &*entry.cast::<ACCESS_ALLOWED_ACE>() };
        let ace_sid = (&ace.SidStart as *const u32).cast_mut().cast();
        let Some(expected_entry) = expected.iter_mut().find(|candidate| {
            !candidate.3
                && candidate.1 == ace.Mask
                && candidate.2 == ace.Header.AceFlags
                && unsafe { EqualSid(candidate.0, ace_sid) } != 0
        }) else {
            anyhow::bail!(
                "refusing to use supervised status directory {}: DACL entry is not trusted",
                path.display()
            );
        };
        expected_entry.3 = true;
    }
    if expected.iter().any(|entry| !entry.3) {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL entry is missing",
            path.display()
        );
    }
    Ok(())
}

pub fn read_status(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    #[cfg(windows)]
    {
        let Some(json) = coven_client::read_windows_daemon_status_for_lifecycle(coven_home)
            .map_err(windows_status_read_error)?
        else {
            return Ok(None);
        };
        let status = parse_daemon_status(&json)?;
        Ok(Some(status))
    }

    #[cfg(not(windows))]
    {
        let path = daemon_status_path(coven_home);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to open daemon status {}", path.display()))
            }
        };
        let json = read_bounded_daemon_status(file).map_err(|error| {
            anyhow::anyhow!("failed to read daemon status {}: {error:#}", path.display())
        })?;
        let status = parse_daemon_status(&json)?;
        Ok(Some(status))
    }
}

fn read_status_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    deadline.remaining("reading Coven daemon lifecycle status")?;
    #[cfg(windows)]
    {
        let Some(json) = coven_client::read_windows_daemon_status_for_lifecycle_until(
            coven_home,
            deadline.instant,
        )
        .map_err(windows_status_read_error)?
        else {
            return Ok(None);
        };
        let status = parse_daemon_status(&json)?;
        deadline.remaining("parsing Coven daemon lifecycle status")?;
        Ok(Some(status))
    }
    #[cfg(not(windows))]
    {
        let status = read_status(coven_home)?;
        deadline.remaining("reading Coven daemon lifecycle status")?;
        Ok(status)
    }
}

#[cfg(windows)]
fn windows_status_read_error(error: coven_client::ClientError) -> anyhow::Error {
    match error {
        coven_client::ClientError::InvalidJson(source) => {
            anyhow::Error::new(DaemonStatusParseError {
                source,
                process_creation_time_present: false,
            })
        }
        error => anyhow::Error::new(error),
    }
}

fn parse_daemon_status(serialized: &str) -> Result<DaemonStatus> {
    let process_creation_time_present = serde_json::from_str::<serde_json::Value>(serialized)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .map(|object| object.contains_key("processCreationTime"))
        })
        .unwrap_or(false);
    serde_json::from_str(serialized).map_err(|source| {
        anyhow::Error::new(DaemonStatusParseError {
            source,
            process_creation_time_present,
        })
    })
}

pub(crate) fn read_status_synchronized(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    let _lock = acquire_daemon_lifecycle_lock(coven_home)?;
    read_status(coven_home)
}

#[cfg(not(windows))]
fn read_bounded_daemon_status(file: std::fs::File) -> Result<String> {
    let size = file
        .metadata()
        .context("failed to inspect daemon status size")?
        .len();
    if size > MAX_DAEMON_STATUS_BYTES as u64 {
        anyhow::bail!("daemon status exceeded the {MAX_DAEMON_STATUS_BYTES}-byte limit");
    }
    let capacity = usize::try_from(size).context("daemon status size was not representable")?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take((MAX_DAEMON_STATUS_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("failed to read bounded daemon status")?;
    if bytes.len() > MAX_DAEMON_STATUS_BYTES {
        anyhow::bail!("daemon status exceeded the {MAX_DAEMON_STATUS_BYTES}-byte limit");
    }
    String::from_utf8(bytes).context("daemon status was not valid UTF-8")
}

pub fn clear_status(coven_home: &Path) -> Result<bool> {
    let path = daemon_status_path(coven_home);
    if !path.exists() {
        return Ok(false);
    }

    std::fs::remove_file(&path)
        .with_context(|| format!("failed to remove daemon status {}", path.display()))?;
    Ok(true)
}

pub fn stop_background_server(coven_home: &Path) -> Result<bool> {
    let deadline = LifecycleOperation::Stop.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    stop_background_server_with_controller_until(&coven_home, &SystemDaemonStopController, deadline)
}

pub fn restart_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<(bool, DaemonStatus)> {
    let deadline = LifecycleOperation::Restart.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    restart_background_server_with_controllers_until(
        &coven_home,
        current_exe,
        started_at,
        &SystemDaemonStopController,
        &SystemDaemonStartController::default(),
        deadline,
    )
}

fn restart_background_server_with_controllers_until(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    stop_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
    deadline: LifecycleDeadline,
) -> Result<(bool, DaemonStatus)> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let was_running =
        stop_background_server_with_controller_until(&coven_home, stop_controller, deadline)?;
    deadline.remaining("starting Coven daemon")?;
    let launched = start_with_budget_observation(
        start_controller,
        &coven_home,
        current_exe,
        started_at,
        deadline,
    )?;
    let Some(status) =
        start_controller.wait_for_running_daemon(&coven_home, &launched, deadline)?
    else {
        anyhow::bail!(
            "started Coven daemon pid {} but its socket did not become ready",
            launched.pid
        );
    };
    deadline.remaining("completing Coven daemon restart")?;
    #[cfg(unix)]
    run_optional_lifecycle_diagnostic(deadline, move |deadline| {
        report_unreachable_duplicate_daemons(coven_home, status.pid, deadline);
    });
    Ok((was_running, status))
}

pub fn background_server_status(coven_home: &Path) -> Result<Option<DaemonStatusState>> {
    background_server_status_locked_with_controller(coven_home, &SystemDaemonStopController)
}

fn background_server_status_locked_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<Option<DaemonStatusState>> {
    let deadline = LifecycleOperation::Status.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    background_server_status_with_controller_until(&coven_home, controller, deadline)
}

trait DaemonStopController {
    fn stop_verified_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome>;
    fn recorded_process_state(&self, status: &DaemonStatus) -> Result<RecordedProcessState>;
    fn status_matches_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<bool>;
    fn authenticated_running_status(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        self.status_matches_running_daemon(coven_home, status, deadline)
            .map(|matches| matches.then(|| status.clone()))
    }
    fn status_from_default_socket(
        &self,
        coven_home: &Path,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        let _ = coven_home;
        let _ = deadline;
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifiedStopOutcome {
    Unverified,
    Exited,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordedProcessState {
    Gone,
    Matching,
    #[cfg(any(windows, test))]
    Mismatched,
    Unverifiable,
}

#[derive(Clone, Copy, Debug)]
enum LifecycleOperation {
    Start,
    Restart,
    Stop,
    Status,
}

impl LifecycleOperation {
    fn deadline(self) -> Result<LifecycleDeadline> {
        self.deadline_at(Instant::now())
    }

    fn deadline_at(self, started: Instant) -> Result<LifecycleDeadline> {
        let timeout = match self {
            Self::Start | Self::Restart => DAEMON_STARTUP_TIMEOUT,
            Self::Stop | Self::Status => DAEMON_LIFECYCLE_TIMEOUT,
        };
        LifecycleDeadline::after_at(started, timeout)
    }
}

#[derive(Clone, Copy, Debug)]
struct LifecycleDeadline {
    instant: Instant,
}

impl LifecycleDeadline {
    #[cfg(test)]
    fn after(timeout: Duration) -> Result<Self> {
        Self::after_at(Instant::now(), timeout)
    }

    fn after_at(started: Instant, timeout: Duration) -> Result<Self> {
        let instant = started
            .checked_add(timeout)
            .context("daemon lifecycle deadline overflowed")?;
        Ok(Self { instant })
    }

    #[cfg(test)]
    fn from_instant(instant: Instant) -> Self {
        Self { instant }
    }

    fn remaining(self, phase: &'static str) -> Result<Duration> {
        self.remaining_at(Instant::now(), phase)
    }

    fn remaining_at(self, now: Instant, phase: &'static str) -> Result<Duration> {
        self.instant
            .checked_duration_since(now)
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| anyhow::anyhow!("timed out {phase}"))
    }
}

#[cfg(any(windows, test))]
fn recorded_windows_process_state(
    status: &DaemonStatus,
    live_creation_time: Option<u64>,
) -> RecordedProcessState {
    let Some(live_creation_time) = live_creation_time else {
        return RecordedProcessState::Gone;
    };
    match status.process_creation_time {
        Some(recorded) if recorded.get() == live_creation_time => RecordedProcessState::Matching,
        Some(_) => RecordedProcessState::Mismatched,
        None => RecordedProcessState::Unverifiable,
    }
}

struct SystemDaemonStopController;

trait DaemonStartController {
    fn start_background_server(
        &self,
        coven_home: &Path,
        current_exe: &Path,
        started_at: String,
    ) -> Result<DaemonStatus>;
    fn wait_for_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>>;
}

#[derive(Default)]
struct SystemDaemonStartController {
    #[cfg(any(windows, test))]
    child: Mutex<Option<std::process::Child>>,
}

impl SystemDaemonStartController {
    #[cfg(any(windows, test))]
    fn child_observation(&self) -> String {
        let Ok(mut child) = self.child.lock() else {
            return "child=observation-lock-poisoned".to_owned();
        };
        let Some(child) = child.as_mut() else {
            return "child=not-retained".to_owned();
        };
        match child.try_wait() {
            Ok(Some(status)) => match status.code() {
                Some(code) => format!("child=exited code={code}"),
                None => "child=exited-without-code".to_owned(),
            },
            Ok(None) => "child=still-running".to_owned(),
            Err(error) => format!("child=observation-error kind={:?}", error.kind()),
        }
    }

    /// The startup health wait that `wait_for_running_daemon` enriches with
    /// startup-failure diagnostics.
    fn await_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(None);
            }
            loop {
                let remaining = deadline.remaining("waiting for Coven daemon startup health")?;
                if let Some(live) = unix_authenticated_daemon_status(coven_home, status, remaining)?
                {
                    return Ok(Some(live));
                }
                let remaining = deadline.remaining("waiting for Coven daemon startup health")?;
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            wait_for_windows_running_daemon_with_identity_probe_until(
                status,
                deadline,
                |pipe_name, deadline| {
                    Ok(daemon_status_from_windows_pipe_until(pipe_name, deadline)?
                        .and_then(|live| resolved_windows_daemon_status(status, &live)))
                },
            )
            .map(Some)
            .with_context(|| self.child_observation())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(Some(status.clone()))
        }
    }
}

impl DaemonStartController for SystemDaemonStartController {
    fn start_background_server(
        &self,
        coven_home: &Path,
        current_exe: &Path,
        started_at: String,
    ) -> Result<DaemonStatus> {
        #[cfg(not(windows))]
        {
            start_background_server(coven_home, current_exe, started_at)
        }
        #[cfg(windows)]
        {
            prevent_background_server_stdio_handle_leaks()?;
            start_background_server_with_spawn(coven_home, current_exe, started_at, |spec| {
                let child = background_server_command(spec).spawn().with_context(|| {
                    format!("failed to start Coven daemon {}", spec.program.display())
                })?;
                let pid = child.id();
                *self
                    .child
                    .lock()
                    .map_err(|_| anyhow::anyhow!("startup child observation lock poisoned"))? =
                    Some(child);
                Ok(pid)
            })
        }
    }

    fn wait_for_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        let diagnostics = startup_failure::Observer::start(coven_home, status, deadline);
        let result = self.await_running_daemon(coven_home, status, deadline);
        diagnostics.enrich(result, deadline)
    }
}

#[cfg(test)]
fn wait_for_windows_running_daemon_with_probe<P>(
    status: &DaemonStatus,
    timeout: Duration,
    probe: P,
) -> Result<bool>
where
    P: FnMut(&str, u32, Duration) -> Result<bool>,
{
    let deadline = LifecycleDeadline::after(timeout)?;
    wait_for_windows_running_daemon_with_probe_until(status, deadline, probe)
}

#[cfg(test)]
fn wait_for_windows_running_daemon_with_probe_until<P>(
    status: &DaemonStatus,
    deadline: LifecycleDeadline,
    mut probe: P,
) -> Result<bool>
where
    P: FnMut(&str, u32, Duration) -> Result<bool>,
{
    wait_for_windows_running_daemon_with_identity_probe_until(
        status,
        deadline,
        |pipe_name, deadline| {
            probe(
                pipe_name,
                status.pid,
                deadline.remaining("waiting for Coven daemon startup health")?,
            )
            .map(|matches| matches.then(|| status.clone()))
        },
    )
    .map(|_| true)
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
enum WindowsStartupReadinessPhase {
    NotProbed,
    UnavailableOrUnmatchedHealth,
    ConnectTimeout,
    NoResponseBytes,
}

#[cfg(any(windows, test))]
impl WindowsStartupReadinessPhase {
    fn label(self) -> &'static str {
        match self {
            Self::NotProbed => "not-probed",
            Self::UnavailableOrUnmatchedHealth => "unavailable-or-unmatched-health",
            Self::ConnectTimeout => "connect-timeout",
            Self::NoResponseBytes => "no-response-bytes",
        }
    }
}

#[cfg(any(windows, test))]
fn wait_for_windows_running_daemon_with_identity_probe_until<P>(
    status: &DaemonStatus,
    deadline: LifecycleDeadline,
    mut probe: P,
) -> Result<DaemonStatus>
where
    P: FnMut(&str, LifecycleDeadline) -> Result<Option<DaemonStatus>>,
{
    let mut last_phase = WindowsStartupReadinessPhase::NotProbed;
    loop {
        let probe_started = Instant::now();
        let probe_timeout = deadline
            .remaining_at(probe_started, "waiting for Coven daemon startup health")
            .with_context(|| {
                format!(
                    "timed out waiting for Coven daemon startup health; last_readiness={}",
                    last_phase.label()
                )
            })?
            .min(WINDOWS_STARTUP_HEALTH_PROBE_SLICE);
        let probe_deadline = LifecycleDeadline {
            instant: probe_started
                .checked_add(probe_timeout)
                .context("Windows daemon startup probe deadline overflowed")?,
        };
        // Startup may precede pipe creation or the accept loop. Bound both
        // connect and silent-response probes within the outer lifecycle deadline.
        match probe(&status.socket, probe_deadline) {
            Ok(Some(live)) => return Ok(live),
            Ok(None) => last_phase = WindowsStartupReadinessPhase::UnavailableOrUnmatchedHealth,
            Err(error) => match windows_startup_pending_phase(&error) {
                Some(phase) => last_phase = phase,
                None => return Err(error),
            },
        }
        let remaining = deadline
            .remaining("waiting for Coven daemon startup health")
            .with_context(|| {
                format!(
                    "timed out waiting for Coven daemon startup health; last_readiness={}",
                    last_phase.label()
                )
            })?;
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// Retry only known startup transport timeouts, never identity or protocol errors.
#[cfg(any(windows, test))]
fn windows_startup_pending_phase(error: &anyhow::Error) -> Option<WindowsStartupReadinessPhase> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<coven_client::ClientError>()
            .and_then(|error| match error {
                coven_client::ClientError::InvalidHttpResponse(message)
                    if message == coven_client::EMPTY_RESPONSE_TIMEOUT_MESSAGE =>
                {
                    Some(WindowsStartupReadinessPhase::NoResponseBytes)
                }
                coven_client::ClientError::Io { operation, source }
                    if *operation == coven_client::WINDOWS_CONNECT_OPERATION
                        && source.kind() == std::io::ErrorKind::TimedOut =>
                {
                    Some(WindowsStartupReadinessPhase::ConnectTimeout)
                }
                _ => None,
            })
    })
}

impl DaemonStopController for SystemDaemonStopController {
    fn stop_verified_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(VerifiedStopOutcome::Unverified);
            }
            let expected = coven_client::LifecycleDaemonStatus {
                pid: status.pid,
                started_at: status.started_at.clone(),
                socket: status.socket.clone(),
            };
            Ok(
                match coven_client::shutdown_unix_daemon(
                    coven_home,
                    &expected,
                    deadline.remaining("authenticating and stopping Coven daemon")?,
                )
                .map_err(anyhow::Error::new)?
                {
                    coven_client::UnixDaemonShutdown::Unavailable
                    | coven_client::UnixDaemonShutdown::IdentityMismatch => {
                        VerifiedStopOutcome::Unverified
                    }
                    coven_client::UnixDaemonShutdown::Exited => VerifiedStopOutcome::Exited,
                    coven_client::UnixDaemonShutdown::TimedOut => VerifiedStopOutcome::TimedOut,
                },
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            let Some(process) = coven_client::open_windows_daemon_process_for_stop_until(
                &status.socket,
                status.pid,
                status.process_creation_time.map(|value| value.get()),
                deadline.instant,
            )
            .map_err(anyhow::Error::new)?
            else {
                return Ok(VerifiedStopOutcome::Unverified);
            };
            anyhow::ensure!(
                process.pid() == status.pid,
                "verified Windows daemon process identity changed before termination"
            );
            Ok(
                if process
                    .shutdown_and_wait_until(deadline.instant)
                    .map_err(anyhow::Error::new)?
                {
                    VerifiedStopOutcome::Exited
                } else {
                    VerifiedStopOutcome::TimedOut
                },
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(VerifiedStopOutcome::Unverified)
        }
    }

    fn recorded_process_state(&self, status: &DaemonStatus) -> Result<RecordedProcessState> {
        #[cfg(unix)]
        {
            let pid = status.pid;
            let pid = libc::pid_t::try_from(pid).context("daemon PID is outside pid_t range")?;
            if unsafe { libc::kill(pid, 0) } == 0 {
                return Ok(RecordedProcessState::Matching);
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(RecordedProcessState::Gone),
                // EPERM proves that the PID exists even though it cannot be
                // inspected or signaled by this process.
                Some(libc::EPERM) => Ok(RecordedProcessState::Unverifiable),
                _ => Err(error).with_context(|| format!("failed to inspect daemon pid {pid}")),
            }
        }
        #[cfg(windows)]
        {
            let live_creation_time = coven_client::windows_process_creation_time(status.pid)
                .map_err(anyhow::Error::new)?;
            Ok(recorded_windows_process_state(status, live_creation_time))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = status;
            Ok(RecordedProcessState::Gone)
        }
    }

    fn status_matches_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<bool> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(false);
            }
            unix_daemon_health_matches_status(
                coven_home,
                status,
                deadline.remaining("probing Coven daemon health")?,
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            // On Windows, probe the named pipe health endpoint.
            Ok(
                daemon_status_from_windows_pipe_until(&status.socket, deadline)?
                    .map(|live| windows_status_matches_authenticated_health(status, &live))
                    .unwrap_or(false),
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(true)
        }
    }

    fn status_from_default_socket(
        &self,
        coven_home: &Path,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        daemon_status_from_default_socket_until(coven_home, deadline)
    }

    fn authenticated_running_status(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(None);
            }
            unix_authenticated_daemon_status(
                coven_home,
                status,
                deadline.remaining("probing Coven daemon health")?,
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            Ok(
                daemon_status_from_windows_pipe_until(&status.socket, deadline)?
                    .and_then(|live| resolved_windows_daemon_status(status, &live)),
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = deadline;
            Ok(Some(status.clone()))
        }
    }
}

#[cfg(test)]
fn stop_background_server_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<bool> {
    stop_background_server_with_controller_until(
        coven_home,
        controller,
        LifecycleDeadline::after(Duration::from_secs(2))?,
    )
}

fn stop_background_server_with_controller_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<bool> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    deadline.remaining("reading Coven daemon lifecycle status")?;
    let status = status_for_stop_until(&coven_home, controller, deadline)?;
    let Some(mut status) = status else {
        return Ok(false);
    };

    let mut retried_recovered_status = false;
    loop {
        deadline.remaining("authenticating and stopping Coven daemon")?;
        match controller
            .stop_verified_daemon(&coven_home, &status, deadline)
            .with_context(|| {
                format!(
                    "failed to stop Coven daemon pid {}; not clearing daemon status",
                    status.pid
                )
            })? {
            VerifiedStopOutcome::Unverified => {
                deadline.remaining("checking Coven daemon process identity")?;
                let process_state = controller.recorded_process_state(&status).with_context(|| {
                    format!(
                        "could not determine whether Coven daemon pid {} is alive with the recorded process identity; not signaling or clearing daemon status",
                        status.pid
                    )
                })?;
                if matches!(
                    process_state,
                    RecordedProcessState::Matching | RecordedProcessState::Unverifiable
                ) {
                    anyhow::bail!(
                        "Coven daemon pid {} could not be verified through its socket; not signaling or clearing daemon status",
                        status.pid
                    );
                }

                let Some(recovered) =
                    recover_authenticated_status_for_stop(&coven_home, controller, deadline)?
                else {
                    break;
                };
                if retried_recovered_status {
                    anyhow::bail!(
                        "recovered Coven daemon identity changed while stopping; refusing to clear daemon status"
                    );
                }
                status = recovered;
                retried_recovered_status = true;
            }
            VerifiedStopOutcome::Exited => break,
            VerifiedStopOutcome::TimedOut => {
                anyhow::bail!(
                    "Coven daemon pid {} did not exit before the lifecycle deadline; not clearing daemon status",
                    status.pid
                );
            }
        }
    }

    clear_status_and_socket_until(&coven_home, deadline)?;
    Ok(true)
}

fn status_for_stop_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    let read_result = read_status_until(coven_home, deadline);
    resolve_status_read_for_stop(coven_home, controller, deadline, read_result)
}

fn resolve_status_read_for_stop(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
    read_result: Result<Option<DaemonStatus>>,
) -> Result<Option<DaemonStatus>> {
    match read_result {
        Ok(Some(status)) => Ok(Some(status)),
        Ok(None) => recover_authenticated_status_for_stop(coven_home, controller, deadline),
        Err(error) => {
            let parse_error = is_daemon_status_parse_error(&error);
            let preserve_if_unresolved =
                !parse_error || daemon_status_process_creation_time_is_malformed(&error);
            match recover_authenticated_status_for_stop(coven_home, controller, deadline)? {
                Some(status) => Ok(Some(status)),
                None if preserve_if_unresolved => Err(error),
                None => {
                    clear_status_and_socket_until(coven_home, deadline)?;
                    Ok(None)
                }
            }
        }
    }
}

fn recover_authenticated_status_for_stop(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    deadline.remaining("recovering Coven daemon lifecycle status")?;
    let Some(candidate) = controller
        .status_from_default_socket(coven_home, deadline)
        .context("failed to authenticate the default Coven daemon socket")?
    else {
        return Ok(None);
    };
    let Some(status) = controller.authenticated_running_status(coven_home, &candidate, deadline)?
    else {
        anyhow::bail!(
            "could not authenticate the recovered Coven daemon identity; refusing to stop or start"
        );
    };
    deadline.remaining("publishing recovered Coven daemon status (before write)")?;
    write_status(coven_home, &status)?;
    deadline.remaining("publishing recovered Coven daemon status (after write)")?;
    Ok(Some(status))
}

#[cfg(test)]
fn background_server_status_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<Option<DaemonStatusState>> {
    background_server_status_with_controller_until(
        coven_home,
        controller,
        LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
    )
}

fn background_server_status_with_controller_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    deadline.remaining("reading Coven daemon lifecycle status")?;
    let status = match read_status_until(&coven_home, deadline) {
        Ok(status) => status,
        Err(error) if is_daemon_status_parse_error(&error) => {
            let preserve_if_unresolved = daemon_status_process_creation_time_is_malformed(&error);
            return recover_corrupt_status_for_status_command(
                &coven_home,
                controller,
                preserve_if_unresolved.then_some(error),
                deadline,
            );
        }
        Err(error) => return Err(error),
    };
    let Some(status) = status else {
        return recover_missing_status_from_default_socket(&coven_home, controller, deadline);
    };

    if let Some(running) =
        controller.authenticated_running_status(&coven_home, &status, deadline)?
    {
        deadline.remaining("verifying Coven daemon health")?;
        if running != status {
            deadline.remaining("publishing resolved Coven daemon status")?;
            write_status(&coven_home, &running)?;
        }
        deadline.remaining("publishing resolved Coven daemon status")?;
        return Ok(Some(DaemonStatusState::Running(running)));
    }

    deadline.remaining("checking Coven daemon process identity")?;
    let process_state = controller.recorded_process_state(&status).with_context(|| {
        format!(
            "could not determine whether Coven daemon pid {} is alive with the recorded process identity; not clearing daemon status",
            status.pid
        )
    })?;
    deadline.remaining("checking Coven daemon process identity")?;
    if matches!(
        process_state,
        RecordedProcessState::Matching | RecordedProcessState::Unverifiable
    ) {
        return Ok(Some(DaemonStatusState::Stale(status)));
    }

    if let Some(recovered) =
        recover_missing_status_from_default_socket(&coven_home, controller, deadline)?
    {
        return Ok(Some(recovered));
    }

    clear_status_and_socket_until(&coven_home, deadline)?;
    Ok(None)
}

fn recover_missing_status_from_default_socket(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let Some(status) = controller.status_from_default_socket(coven_home, deadline)? else {
        return Ok(None);
    };

    if let Some(running) = controller.authenticated_running_status(coven_home, &status, deadline)? {
        deadline.remaining("verifying recovered Coven daemon health")?;
        deadline.remaining("publishing recovered Coven daemon status (before write)")?;
        write_status(coven_home, &running)?;
        deadline.remaining("publishing recovered Coven daemon status (after write)")?;
        return Ok(Some(DaemonStatusState::Running(running)));
    }

    deadline.remaining("checking recovered Coven daemon process identity")?;
    let process_state = controller.recorded_process_state(&status).with_context(|| {
        format!(
            "could not determine whether recovered Coven daemon pid {} still has the recorded process identity",
            status.pid
        )
    })?;
    deadline.remaining("checking recovered Coven daemon process identity")?;
    if matches!(
        process_state,
        RecordedProcessState::Matching | RecordedProcessState::Unverifiable
    ) {
        return Ok(Some(DaemonStatusState::Stale(status)));
    }

    Ok(None)
}

#[cfg(test)]
fn ensure_background_server_with_controllers(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    status_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
) -> Result<DaemonStatus> {
    ensure_background_server_with_controllers_until(
        coven_home,
        current_exe,
        started_at,
        status_controller,
        start_controller,
        LifecycleOperation::Start.deadline()?,
    )
}

fn ensure_background_server_with_controllers_until(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    status_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
    deadline: LifecycleDeadline,
) -> Result<DaemonStatus> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    match background_server_status_with_controller_until(&coven_home, status_controller, deadline)?
    {
        Some(DaemonStatusState::Running(status)) => Ok(status),
        Some(DaemonStatusState::Stale(status)) => anyhow::bail!(
            "Coven daemon pid {} is recorded but unreachable; run `coven daemon restart`",
            status.pid
        ),
        None => {
            deadline.remaining("starting Coven daemon")?;
            let launched = start_with_budget_observation(
                start_controller,
                &coven_home,
                current_exe,
                started_at,
                deadline,
            )?;
            deadline.remaining("waiting for Coven daemon startup health")?;
            let Some(status) =
                start_controller.wait_for_running_daemon(&coven_home, &launched, deadline)?
            else {
                anyhow::bail!(
                    "started Coven daemon pid {} but its socket did not become ready",
                    launched.pid
                )
            };
            deadline.remaining("completing Coven daemon startup")?;
            Ok(status)
        }
    }
}

#[derive(Clone, Copy)]
enum StartupSpawnPhase {
    Before,
    After,
}

fn format_startup_budget(
    phase: StartupSpawnPhase,
    deadline: LifecycleDeadline,
    observed: Instant,
) -> String {
    let phase = match phase {
        StartupSpawnPhase::Before => "before-spawn",
        StartupSpawnPhase::After => "after-spawn",
    };
    format!(
        "startup_budget phase={phase} remaining_ms={}",
        deadline
            .instant
            .saturating_duration_since(observed)
            .as_millis()
    )
}

fn start_with_budget_observation(
    controller: &dyn DaemonStartController,
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    deadline: LifecycleDeadline,
) -> Result<DaemonStatus> {
    let before = Instant::now();
    let result = controller.start_background_server(coven_home, current_exe, started_at);
    let after = Instant::now();
    let observations = [
        (StartupSpawnPhase::Before, before),
        (StartupSpawnPhase::After, after),
    ];
    let diagnostics = record_startup_budget_observations(coven_home, deadline, observations);
    result.and_then(|status| diagnostics.map(|()| status))
}

fn record_startup_budget_observations(
    coven_home: &Path,
    deadline: LifecycleDeadline,
    observations: [(StartupSpawnPhase, Instant); 2],
) -> Result<()> {
    const PHASE: &str = "recording startup budget observations";
    deadline.remaining(PHASE)?;
    let home = coven_home.to_path_buf();
    let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
    // Logging can wait on a mutex or filesystem. Only the remaining original
    // lifecycle budget may be spent waiting for this diagnostic worker.
    let _worker = std::thread::Builder::new()
        .name("coven-startup-diagnostics".to_owned())
        .spawn(move || {
            for (phase, observed) in observations {
                if Instant::now() >= deadline.instant {
                    break;
                }
                append_daemon_recovery_log(
                    &home,
                    &format_startup_budget(phase, deadline, observed),
                );
            }
            let _ = finished_tx.send(());
        })
        .context("starting startup budget diagnostic worker")?;
    finished_rx
        .recv_timeout(deadline.remaining(PHASE)?)
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => anyhow::anyhow!("timed out {PHASE}"),
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                anyhow::anyhow!("startup budget diagnostic worker disconnected")
            }
        })
}

fn is_daemon_status_parse_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<serde_json::Error>().is_some()
            || cause.downcast_ref::<DaemonStatusParseError>().is_some()
    })
}

fn daemon_status_process_creation_time_is_malformed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<DaemonStatusParseError>()
            .is_some_and(|error| error.process_creation_time_present)
    })
}

fn recover_corrupt_status_for_status_command(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    unresolved_error: Option<anyhow::Error>,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let recovered = match controller.status_from_default_socket(coven_home, deadline) {
        Ok(Some(status)) => {
            controller.authenticated_running_status(coven_home, &status, deadline)?
        }
        Ok(None) | Err(_) => None,
    };
    if let Some(status) = recovered {
        deadline.remaining("verifying recovered Coven daemon health")?;
        deadline.remaining("publishing recovered Coven daemon status (before write)")?;
        write_status(coven_home, &status)?;
        deadline.remaining("publishing recovered Coven daemon status (after write)")?;
        return Ok(Some(DaemonStatusState::Running(status)));
    }
    if let Some(error) = unresolved_error {
        Err(error)
    } else {
        clear_status_and_socket_until(coven_home, deadline)?;
        Ok(None)
    }
}

fn clear_status_and_socket(coven_home: &Path) -> Result<()> {
    let Some(_serve_lock) = try_acquire_serve_lock(coven_home)? else {
        return Ok(());
    };
    clear_status(coven_home)?;
    let socket = daemon_socket_path(coven_home);
    if socket.exists() {
        std::fs::remove_file(&socket)
            .with_context(|| format!("failed to remove daemon socket {}", socket.display()))?;
    }
    Ok(())
}

fn clear_status_and_socket_until(coven_home: &Path, deadline: LifecycleDeadline) -> Result<()> {
    deadline.remaining("cleaning up Coven daemon lifecycle state")?;
    clear_status_and_socket(coven_home)?;
    deadline.remaining("cleaning up Coven daemon lifecycle state")?;
    Ok(())
}

#[cfg(all(test, unix))]
fn daemon_status_from_default_socket(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    daemon_status_from_default_socket_until(
        coven_home,
        LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
    )
}

#[cfg(unix)]
fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_health_home(
        coven_home,
        deadline.remaining("probing default Coven daemon socket")?,
    )
}

#[cfg(windows)]
fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_pipe_until(&daemon_windows_pipe_name(coven_home)?, deadline)
}

#[cfg(not(any(unix, windows)))]
fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    let _ = coven_home;
    let _ = deadline;
    Ok(None)
}

#[cfg(any(windows, test))]
fn windows_status_matches_authenticated_health(
    recorded: &DaemonStatus,
    live: &DaemonStatus,
) -> bool {
    recorded.pid == live.pid
        && recorded.started_at == live.started_at
        && recorded.socket == live.socket
        && match recorded.process_creation_time {
            Some(recorded_creation_time) => {
                live.process_creation_time == Some(recorded_creation_time)
            }
            None => true,
        }
}

#[cfg(any(windows, test))]
fn resolved_windows_daemon_status(
    recorded: &DaemonStatus,
    live: &DaemonStatus,
) -> Option<DaemonStatus> {
    windows_status_matches_authenticated_health(recorded, live).then(|| live.clone())
}

#[cfg(test)]
fn daemon_status_from_windows_probe<P>(pipe_name: &str, probe: P) -> Result<Option<DaemonStatus>>
where
    P: FnOnce(
        &str,
        Duration,
    )
        -> std::result::Result<Option<(u16, Vec<u8>, u32, u64)>, coven_client::ClientError>,
{
    daemon_status_from_windows_probe_until(
        pipe_name,
        LifecycleDeadline::after(Duration::from_secs(2))?,
        probe,
    )
}

#[cfg(any(windows, test))]
fn daemon_status_from_windows_probe_until<P>(
    pipe_name: &str,
    deadline: LifecycleDeadline,
    probe: P,
) -> Result<Option<DaemonStatus>>
where
    P: FnOnce(
        &str,
        Duration,
    )
        -> std::result::Result<Option<(u16, Vec<u8>, u32, u64)>, coven_client::ClientError>,
{
    let timeout = deadline.remaining("probing Windows daemon health")?;
    let Some((response_status, body, server_pid, server_creation_time)) =
        probe(pipe_name, timeout).map_err(anyhow::Error::new)?
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        response_status == 200,
        "Windows daemon health returned HTTP {response_status}"
    );
    let body: DaemonHealthStatus =
        serde_json::from_slice(&body).context("failed to parse Windows health response")?;
    let Some(mut daemon) = body.daemon.filter(|_| body.ok) else {
        return Ok(None);
    };
    anyhow::ensure!(
        daemon.socket == pipe_name,
        "Windows daemon health reported a pipe for a different Coven home"
    );
    anyhow::ensure!(
        daemon.pid == server_pid,
        "Windows daemon health PID did not match the authenticated pipe server"
    );
    match daemon.process_creation_time {
        Some(reported) => anyhow::ensure!(
            reported.get() == server_creation_time,
            "Windows daemon health process creation time did not match the authenticated pipe server"
        ),
        None => {
            daemon.process_creation_time =
                Some(WindowsProcessCreationTime::new(server_creation_time)?);
        }
    }
    Ok(Some(daemon))
}

#[cfg(all(windows, test))]
fn daemon_status_from_windows_pipe(pipe_name: &str) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_pipe_with_timeout(pipe_name, Duration::from_secs(2))
}

#[cfg(all(windows, test))]
fn daemon_status_from_windows_pipe_with_timeout(
    pipe_name: &str,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_probe_until(
        pipe_name,
        LifecycleDeadline::after(timeout)?,
        |pipe_name, timeout| {
            coven_client::probe_windows_daemon_health_with_identity(pipe_name, timeout).map(
                |probe| {
                    probe.map(|probe| {
                        (
                            probe.status,
                            probe.body,
                            probe.server_pid,
                            probe.process_creation_time,
                        )
                    })
                },
            )
        },
    )
}

#[cfg(windows)]
fn daemon_status_from_windows_pipe_until(
    pipe_name: &str,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_probe_until(pipe_name, deadline, |pipe_name, _| {
        coven_client::probe_windows_daemon_health_with_identity_until(pipe_name, deadline.instant)
            .map(|probe| {
                probe.map(|probe| {
                    (
                        probe.status,
                        probe.body,
                        probe.server_pid,
                        probe.process_creation_time,
                    )
                })
            })
    })
}

/// Read one HTTP response without relying on the peer closing the transport.
///
/// Local sockets and especially Windows named pipes may remain open after a
/// response. HTTP/1.1 frames the body with Content-Length, so consume exactly
/// that many bytes. The reader is expected to be nonblocking; WouldBlock is
/// retried until `timeout` expires.
#[cfg(test)]
pub(crate) fn read_http_response_with_deadline<R: Read>(
    reader: &mut R,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    const MAX_RESPONSE_HEADERS: usize = 64 * 1024;

    let deadline = Instant::now() + timeout;
    let mut received = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 4096];
    let mut framing: Option<(u16, usize, usize)> = None;

    loop {
        if let Some((status, body_start, content_length)) = framing {
            if received.len() >= body_start + content_length {
                return Ok((
                    status,
                    received[body_start..body_start + content_length].to_vec(),
                ));
            }
        }
        if Instant::now() >= deadline {
            anyhow::bail!("timed out reading Coven daemon HTTP response");
        }

        match reader.read(&mut chunk) {
            Ok(0) => anyhow::bail!(
                "Coven daemon closed the connection before its HTTP response completed"
            ),
            Ok(n) => {
                received.extend_from_slice(&chunk[..n]);
                if framing.is_none() {
                    if received.len() > MAX_RESPONSE_HEADERS {
                        anyhow::bail!("Coven daemon HTTP response headers exceeded {MAX_RESPONSE_HEADERS} bytes");
                    }
                    if let Some(header_end) = find_http_header_end(&received) {
                        let status = response_status(&received[..header_end])?;
                        let content_length = response_content_length(&received[..header_end])?;
                        if content_length > max_body_bytes {
                            anyhow::bail!(
                                "Coven daemon HTTP response body exceeded {max_body_bytes} bytes"
                            );
                        }
                        framing = Some((status, header_end + 4, content_length));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("failed to read Windows health response"),
        }
    }
}

#[cfg(test)]
fn response_status(headers: &[u8]) -> Result<u16> {
    let headers =
        std::str::from_utf8(headers).context("daemon HTTP response headers were not UTF-8")?;
    headers
        .split("\r\n")
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("daemon HTTP response omitted its status")?
        .parse::<u16>()
        .context("daemon HTTP response had an invalid status")
}

#[cfg(test)]
fn find_http_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

#[cfg(test)]
fn response_content_length(headers: &[u8]) -> Result<usize> {
    let headers =
        std::str::from_utf8(headers).context("daemon HTTP response headers were not UTF-8")?;
    headers
        .split("\r\n")
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim())
        })
        .context("daemon HTTP response omitted Content-Length")?
        .parse::<usize>()
        .context("daemon HTTP response had an invalid Content-Length")
}

#[cfg(unix)]
fn unix_daemon_health_matches_status(
    coven_home: &Path,
    expected: &DaemonStatus,
    timeout: Duration,
) -> Result<bool> {
    unix_authenticated_daemon_status(coven_home, expected, timeout).map(|status| status.is_some())
}

#[cfg(unix)]
fn unix_authenticated_daemon_status(
    coven_home: &Path,
    expected: &DaemonStatus,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    if !unix_status_matches_selected_home(coven_home, expected) {
        return Ok(None);
    }
    Ok(coven_client::probe_unix_daemon_health(coven_home, timeout)
        .map_err(anyhow::Error::new)?
        .filter(|status| status.pid == expected.pid && status.started_at == expected.started_at)
        .map(|status| DaemonStatus {
            pid: status.pid,
            started_at: status.started_at,
            socket: status.socket,
            process_creation_time: None,
        }))
}

#[cfg(unix)]
fn daemon_status_from_health_home(
    coven_home: &Path,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    Ok(coven_client::probe_unix_daemon_health(coven_home, timeout)
        .map_err(anyhow::Error::new)?
        .map(|status| DaemonStatus {
            pid: status.pid,
            started_at: status.started_at,
            socket: status.socket,
            process_creation_time: None,
        }))
}

fn canonical_lifecycle_home(coven_home: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        coven_client::validate_unix_daemon_path_encoding(coven_home).map_err(anyhow::Error::new)?;
        ensure_private_coven_home(coven_home)?;
        coven_client::canonical_unix_daemon_home(coven_home).map_err(anyhow::Error::new)
    }
    #[cfg(not(unix))]
    {
        ensure_windows_supervised_or_private_coven_home(coven_home)?;
        Ok(coven_home.to_path_buf())
    }
}

#[cfg(unix)]
fn unix_status_matches_selected_home(coven_home: &Path, status: &DaemonStatus) -> bool {
    use std::os::unix::fs::MetadataExt;

    let selected = daemon_socket_path(coven_home);
    let recorded = Path::new(&status.socket);
    if recorded.is_absolute() && recorded == selected {
        return true;
    }
    let same_socket = |candidate: &Path| {
        let (Ok(selected_canonical), Ok(recorded_canonical)) = (
            std::fs::canonicalize(&selected),
            std::fs::canonicalize(candidate),
        ) else {
            return false;
        };
        if recorded_canonical != selected_canonical {
            return false;
        }
        let (Ok(selected), Ok(recorded)) = (
            std::fs::metadata(selected_canonical),
            std::fs::metadata(recorded_canonical),
        ) else {
            return false;
        };
        selected.dev() == recorded.dev() && selected.ino() == recorded.ino()
    };
    if recorded.is_absolute() {
        return same_socket(recorded);
    }
    same_socket(recorded)
        || selected
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .any(|base| same_socket(&base.join(recorded)))
}

// `bind_tcp_listener` plus the accepted-stream handler expose the TCP transport
// so it can be tested in isolation; `serve_forever` wires them into the daemon's
// accept loop alongside the Unix socket listener.
//
// TCP gets read/write timeouts and a Content-Length cap because — unlike the
// Unix socket — a misbehaving network client can otherwise hold the API
// thread indefinitely (slowloris) or force a huge allocation by claiming a
// large body.
#[cfg(unix)]
pub const TCP_IO_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(unix)]
pub const MAX_TCP_BODY_BYTES: usize = 1024 * 1024;

/// Body cap for Unix socket and Windows named pipe transports.
/// These transports are local-only, so the risk is lower than TCP, but a
/// runaway or hostile local process should not be able to allocate unbounded
/// memory. 4 MiB is generous for any legitimate request payload.
pub const MAX_SOCKET_BODY_BYTES: usize = 4 * 1024 * 1024;

/// I/O timeout for Unix socket connections. The Windows named-pipe backend
/// does not support transport timeouts; those requests use isolated handler
/// threads and client-side response deadlines instead.
#[cfg_attr(windows, allow(dead_code))]
pub const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(60);

#[cfg(unix)]
fn ensure_loopback_addrs(addrs: &[SocketAddr]) -> Result<()> {
    if addrs.is_empty() {
        anyhow::bail!("TCP listener address did not resolve to any sockets");
    }
    let non_loopback_addrs: Vec<SocketAddr> = addrs
        .iter()
        .copied()
        .filter(|addr| !addr.ip().is_loopback())
        .collect();
    if !non_loopback_addrs.is_empty() {
        let non_loopback_addrs = non_loopback_addrs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "refusing to bind Coven TCP API to non-loopback address(es): {non_loopback_addrs}; use 127.0.0.1 or ::1"
        );
    }
    Ok(())
}

#[cfg(unix)]
pub fn bind_tcp_listener<A: ToSocketAddrs>(addr: A) -> Result<TcpListener> {
    let addrs: Vec<SocketAddr> = addr
        .to_socket_addrs()
        .context("failed to resolve Coven TCP listener address")?
        .collect();
    ensure_loopback_addrs(&addrs)?;
    let listener =
        TcpListener::bind(&addrs[..]).with_context(|| "failed to bind Coven TCP listener")?;
    Ok(listener)
}

/// True when a per-connection error is just the client hanging up mid-exchange
/// — a disconnected browser SSE stream, an abandoned poll, a proxy that timed
/// out — rather than a genuine server-side fault. These are routine under
/// Coven's SSE + polling load and must not spam the daemon log or
/// `daemon-recovery.log`; see the accept-loop notes on "broken pipe" pile-ups.
///
/// Walks the whole `anyhow` chain because the response-write path wraps the
/// underlying `io::Error` in `.context(...)`, so the disconnect kind is not at
/// the head of the chain.
fn is_client_disconnect(error: &anyhow::Error) -> bool {
    use std::io::ErrorKind;
    error.chain().any(|cause| {
        cause.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ErrorKind::BrokenPipe
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::UnexpectedEof
                    | ErrorKind::WriteZero
            )
        })
    })
}

#[cfg(unix)]
#[cfg(test)]
pub fn serve_next_tcp_connection(
    listener: &TcpListener,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    allowed_hosts: &[String],
) -> Result<()> {
    let (stream, _) = listener
        .accept()
        .context("failed to accept TCP API connection")?;
    serve_accepted_tcp_connection(stream, coven_home, status, runtime, allowed_hosts)
}

#[cfg(all(unix, test))]
fn serve_accepted_tcp_connection(
    stream: TcpStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    allowed_hosts: &[String],
) -> Result<()> {
    serve_accepted_tcp_connection_with_keep_alive(
        stream,
        coven_home,
        status,
        runtime,
        allowed_hosts,
        &|| !daemon_termination_requested(),
    )
}

#[cfg(unix)]
fn serve_accepted_tcp_connection_with_keep_alive(
    stream: TcpStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    allowed_hosts: &[String],
    can_keep_alive: &dyn Fn() -> bool,
) -> Result<()> {
    // Production may place the listener in nonblocking mode so its auxiliary
    // accept thread can observe daemon shutdown. Accepted sockets must retain
    // the ordinary bounded blocking request semantics.
    stream
        .set_nonblocking(false)
        .context("failed to configure accepted TCP API connection")?;
    stream
        .set_read_timeout(Some(TCP_IO_TIMEOUT))
        .context("failed to set TCP read timeout")?;
    stream
        .set_write_timeout(Some(TCP_IO_TIMEOUT))
        .context("failed to set TCP write timeout")?;
    let read = stream.try_clone().context("failed to clone TCP stream")?;
    let configure_stream = || {
        stream
            .set_write_timeout(Some(crate::main_session_events::WRITE_TIMEOUT))
            .context("failed to bound SSE writes")
    };
    let set_read_timeout = |timeout: Option<Duration>| {
        let _ = stream.set_read_timeout(Some(timeout.unwrap_or(TCP_IO_TIMEOUT)));
    };
    handle_http_stream_with_lifecycle(
        read,
        &stream,
        coven_home,
        status,
        runtime,
        Some(MAX_TCP_BODY_BYTES),
        HttpStreamPolicy {
            host_guard: HostGuard::Loopback { allowed_hosts },
            lifecycle: LifecycleControl::Disabled,
            configure_stream: Some(&configure_stream),
            keep_alive: Some(KeepAliveControl {
                can_keep_alive,
                set_read_timeout: Some(&set_read_timeout),
            }),
        },
    )
    .map(|_| ())
}

#[cfg(unix)]
pub fn bind_api_socket(coven_home: &Path) -> Result<UnixListener> {
    bind_api_socket_with_publisher(coven_home, |staged, target| {
        std::fs::hard_link(staged, target)
    })
}

#[cfg(unix)]
fn bind_api_socket_with_publisher(
    coven_home: &Path,
    publish: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<UnixListener> {
    ensure_private_coven_home(coven_home)?;
    let socket_path = daemon_socket_path(coven_home);
    // Fail closed if the socket path would resolve outside the trusted state
    // directory: socket creation and cleanup must never cross the COVEN_HOME
    // boundary. daemon_socket_path() builds `<coven_home>/coven.sock`, so this is
    // an explicit guard so a future change can't let it escape. See docs/AUTH.md
    // "Current hardening gap".
    ensure_socket_path_fits(coven_home)?;
    if socket_path.parent() != Some(coven_home) {
        anyhow::bail!(
            "refusing to bind Coven API socket {}: resolves outside Coven home {}",
            socket_path.display(),
            coven_home.display()
        );
    }
    // Only ever replace a genuine, non-symlink socket. Blindly removing
    // whatever sits at the path would follow an attacker-planted symlink or
    // delete an unrelated file. See docs/AUTH.md "Current hardening gap".
    match std::fs::symlink_metadata(&socket_path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                anyhow::bail!(
                    "refusing to bind Coven API socket {}: path is a symlink",
                    socket_path.display()
                );
            }
            if !file_type.is_socket() {
                anyhow::bail!(
                    "refusing to bind Coven API socket {}: path exists and is not a socket",
                    socket_path.display()
                );
            }
            // SAFETY: geteuid() only reads the effective uid and cannot fail.
            check_owned_by_current_user(&socket_path, metadata.uid(), unsafe { libc::geteuid() })?;
            // Break the socket-takeover orphan cycle: before unlinking and
            // rebinding, probe the existing socket's /health endpoint. If a live
            // daemon is already serving here, refuse to take over. Removing its
            // socket inode would not stop it — the incumbent keeps running on the
            // now-unlinked inode (no longer reachable by new clients, but never
            // exiting), leaking a zombie that competes for the path. Repeated
            // takeovers are how a single daemon turns into dozens. Only a dead or
            // stale socket — connection refused, or a non-ok health body — may be
            // reclaimed. See OpenCoven/coven#197 and docs/AUTH.md.
            if let Ok(Some(incumbent)) =
                daemon_status_from_health_home(coven_home, Duration::from_secs(2))
            {
                anyhow::bail!(
                    "a healthy Coven daemon (pid {}) is already serving {}; refusing to take over",
                    incumbent.pid,
                    socket_path.display()
                );
            }
            std::fs::remove_file(&socket_path).with_context(|| {
                format!("failed to remove stale socket {}", socket_path.display())
            })?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| {
                format!("failed to inspect socket path {}", socket_path.display())
            });
        }
    }
    // Keep the temporary name no longer than coven.sock, preserving Unix path limits.
    let staged = tempfile::Builder::new()
        .prefix(".")
        .rand_bytes(8)
        .tempfile_in(coven_home)
        .context("reserving private daemon socket staging path")?
        .into_temp_path();
    std::fs::remove_file(&staged).context("preparing reserved daemon socket staging path")?;
    let listener = UnixListener::bind(&staged)
        .with_context(|| format!("failed to bind Coven API socket {}", socket_path.display()))?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600)).with_context(
        || {
            format!(
                "failed to set Coven API socket permissions {}",
                socket_path.display()
            )
        },
    )?;
    // A hard link publishes the already-private socket without replacing a raced entry.
    publish(&staged, &socket_path).context("publishing private Coven API socket")?;
    staged
        .close()
        .context("removing daemon socket staging path")?;
    Ok(listener)
}

pub fn daemon_recovery_log_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon-recovery.log")
}

const DAEMON_RECOVERY_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DAEMON_RECOVERY_LOG_BACKUPS: u8 = 3;
const DAEMON_RECOVERY_LOG_TRUNCATION_MARKER: &str = "... [truncated]\n";

fn recovery_log_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn format_daemon_recovery_log_entry(timestamp: &str, msg: &str) -> String {
    let prefix = format!("[{timestamp}] ");
    let max_bytes = DAEMON_RECOVERY_LOG_MAX_BYTES as usize;
    let full_len = prefix.len().saturating_add(msg.len()).saturating_add(1);
    let mut line = String::with_capacity(full_len.min(max_bytes));
    line.push_str(&prefix);
    if full_len <= max_bytes {
        line.push_str(msg);
        line.push('\n');
    } else {
        let message_bytes = max_bytes
            .saturating_sub(prefix.len())
            .saturating_sub(DAEMON_RECOVERY_LOG_TRUNCATION_MARKER.len());
        let mut truncate_at = message_bytes.min(msg.len());
        while !msg.is_char_boundary(truncate_at) {
            truncate_at -= 1;
        }
        line.push_str(&msg[..truncate_at]);
        line.push_str(DAEMON_RECOVERY_LOG_TRUNCATION_MARKER);
    }
    line
}

pub fn append_daemon_recovery_log(coven_home: &Path, msg: &str) {
    let path = daemon_recovery_log_path(coven_home);
    let line = format_daemon_recovery_log_entry(&crate::api::current_timestamp(), msg);
    let _guard = recovery_log_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    rotate_recovery_log(
        &path,
        line.len() as u64,
        DAEMON_RECOVERY_LOG_MAX_BYTES,
        DAEMON_RECOVERY_LOG_BACKUPS,
    );
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    if let Ok(mut f) = options.open(&path) {
        if f.metadata().is_ok_and(|metadata| metadata.is_file()) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

fn rotate_recovery_log(path: &Path, incoming_bytes: u64, max_bytes: u64, backups: u8) {
    let current_bytes = std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    if current_bytes.saturating_add(incoming_bytes) <= max_bytes {
        return;
    }

    for index in (1..=backups).rev() {
        let destination = PathBuf::from(format!("{}.{}", path.display(), index));
        let source = if index == 1 {
            path.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{}", path.display(), index - 1))
        };
        if source.exists() {
            // Windows does not replace an existing destination for
            // `std::fs::rename`, unlike Unix. Only remove a slot immediately
            // before replacing it, so a lone older archive survives a partial
            // prior rotation where its newer source is absent.
            let _ = std::fs::remove_file(&destination);
            let _ = std::fs::rename(source, destination);
        }
    }
}

fn start_threads_proposal_scheduler(coven_home: &Path) -> Result<()> {
    if crate::threads_clock::fixture_mode_enabled(coven_home)? {
        return Ok(());
    }
    if let Err(error) = crate::api::process_due_threads_proposals(coven_home) {
        append_daemon_recovery_log(
            coven_home,
            &format!("threads scheduler startup pass failed: {error:#}"),
        );
    }
    let home = coven_home.to_path_buf();
    std::thread::Builder::new()
        .name("coven-threads-scheduler".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            if let Err(error) = crate::api::process_due_threads_proposals(&home) {
                append_daemon_recovery_log(
                    &home,
                    &format!("threads scheduler pass failed: {error:#}"),
                );
            }
        })
        .context("failed to spawn threads proposal scheduler")?;
    Ok(())
}

/// Starts asynchronous, bounded SQLite retention. The initial pass waits for
/// the interval so daemon startup never pays maintenance latency, and the
/// store helper intentionally performs no automatic VACUUM.
/// How often the daemon checks its registered sessions for a missing harness.
const LIVENESS_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// How long a registered session may lack a live harness before a `running`
/// row is orphaned (#1196). A normal exit persists within milliseconds of
/// leaving the registry. The margin absorbs an event-writer backlog, so the
/// sweep only settles exits that were never going to land.
const LOST_SESSION_GRACE: Duration = Duration::from_secs(120);

/// Reconcile sessions whose harness died without a persisted exit. Before
/// this, only a daemon restart moved them out of `running` (#1196).
fn start_session_liveness_sweeper(
    coven_home: &Path,
    runtime: &Arc<LiveSessionRuntime>,
) -> Result<()> {
    let home = coven_home.to_path_buf();
    let runtime = Arc::downgrade(runtime);
    std::thread::Builder::new()
        .name("coven-session-liveness".into())
        .spawn(move || loop {
            std::thread::sleep(LIVENESS_SWEEP_INTERVAL);
            let Some(runtime) = runtime.upgrade() else {
                return;
            };
            if runtime.shutting_down.load(Ordering::Acquire) {
                return;
            }
            let lost = runtime.lost_sessions(Instant::now(), process_group_live);
            if lost.is_empty() {
                continue;
            }
            let conn = match crate::store::open_store(&home.join("coven.sqlite3")) {
                Ok(conn) => conn,
                Err(error) => {
                    eprintln!("coven daemon: liveness sweep could not open the store: {error:#}");
                    continue;
                }
            };
            let orphaned =
                runtime.settle_lost_sessions(&conn, &lost, &crate::api::current_timestamp());
            if !orphaned.is_empty() {
                append_daemon_recovery_log(
                    &home,
                    &format!(
                        "orphaned sessions with no live harness: {}",
                        orphaned.join(", ")
                    ),
                );
            }
        })
        .context("failed to spawn session liveness sweeper")?;
    Ok(())
}

/// Whether any process remains in `group`. An unreadable group counts as
/// live, so the sweep never orphans a session it cannot prove dead.
fn process_group_live(group: u32) -> bool {
    #[cfg(unix)]
    {
        pty_runner::unix_process_group_live(group).unwrap_or(true)
    }
    #[cfg(not(unix))]
    {
        let _ = group;
        true
    }
}

fn start_store_maintenance_scheduler(coven_home: &Path) -> Result<()> {
    const INTERVAL: Duration = Duration::from_secs(60);
    let home = coven_home.to_path_buf();
    std::thread::Builder::new()
        .name("coven-store-maintenance".into())
        .spawn(move || loop {
            std::thread::sleep(INTERVAL);
            let now = crate::api::current_timestamp();

            // The store helper owns the bounded convergence loop so one
            // scheduler tick cannot multiply the configured batch budget.
            match crate::store::run_scheduled_maintenance(&home, &now) {
                Ok(report) => refresh_storage_health_after_maintenance(&home, &report),
                Err(error) => {
                    let details = format!("store maintenance pass failed: {error:#}");
                    record_store_maintenance_failure(&home, &details);
                }
            }
        })
        .context("failed to spawn store maintenance scheduler")?;
    Ok(())
}

fn refresh_storage_health_after_maintenance(
    coven_home: &Path,
    report: &crate::store::ScheduledMaintenanceReport,
) {
    if report.blocked_by_free_disk {
        return;
    }

    let store_path = coven_home.join("coven.sqlite3");
    match crate::store::open_initialized_store(&store_path).and_then(|conn| {
        crate::store::refresh_storage_health_snapshot_from_connection(coven_home, &conn, None)
    }) {
        Ok(()) => {}
        Err(error) => {
            let details = format!("storage health snapshot refresh failed: {error:#}");
            record_store_maintenance_failure(coven_home, &details);
        }
    }
}

fn record_store_maintenance_failure(coven_home: &Path, details: &str) {
    record_store_maintenance_failure_with_free_disk_check(
        coven_home,
        details,
        fs2::available_space(coven_home),
    );
}

fn record_store_maintenance_failure_with_free_disk_check(
    coven_home: &Path,
    details: &str,
    free_disk_check: std::io::Result<u64>,
) {
    append_daemon_recovery_log(coven_home, details);
    let known_free_disk_bytes = free_disk_check.as_ref().ok().copied();
    if let Err(error) = crate::store::mark_storage_health_snapshot_maintenance_failure(
        coven_home,
        known_free_disk_bytes,
        None,
    ) {
        append_daemon_recovery_log(
            coven_home,
            &format!("failed to mark storage health snapshot degraded: {error:#}"),
        );
    }
    match free_disk_check {
        Ok(free_disk_bytes) if free_disk_bytes >= crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES => {
            crate::store::record_maintenance_error(coven_home, details);
        }
        Ok(_) => {}
        Err(error) => append_daemon_recovery_log(
            coven_home,
            &format!(
                "store maintenance error not persisted: failed to inspect free disk: {error:#}"
            ),
        ),
    }
}

/// Cleans up the Unix-domain socket file and `daemon.json` when the daemon
/// exits via any path that runs destructors — normal return, `Err` propagation,
/// or panic unwinding. This is what prevents orphaned `~/.coven/coven.sock`
/// files from appearing when the daemon crashes (see OpenCoven/coven#197).
/// SIGKILL bypasses Drop. SIGTERM / SIGINT / SIGHUP only set a signal-safe
/// flag; the accept loop then drains live process ownership before this guard
/// removes endpoint metadata during normal unwinding.
#[cfg(unix)]
struct ShutdownGuard {
    socket_path: PathBuf,
    status_path: PathBuf,
    pid: u32,
}

#[cfg(unix)]
impl Drop for ShutdownGuard {
    fn drop(&mut self) {
        if daemon_status_file_pid(&self.status_path) == Some(self.pid) {
            let _ = std::fs::remove_file(&self.socket_path);
            let _ = std::fs::remove_file(&self.status_path);
        }
    }
}

#[cfg(unix)]
fn daemon_status_file_pid(status_path: &Path) -> Option<u32> {
    std::fs::File::open(status_path)
        .ok()
        .and_then(|file| read_bounded_daemon_status(file).ok())
        .and_then(|json| serde_json::from_str::<DaemonStatus>(&json).ok())
        .map(|status| status.pid)
}

#[cfg(any(unix, windows))]
static DAEMON_TERMINATION_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_termination_signal(sig: libc::c_int) {
    // Only async-signal-safe work belongs here. AtomicBool uses a lock-free
    // primitive on Coven's supported Unix targets and write(2) is signal-safe.
    // No allocation, lock, or destructor runs in the handler itself.
    DAEMON_TERMINATION_REQUESTED.store(true, Ordering::Release);
    let msg: &[u8] = b"coven daemon: received termination signal, shutting down\n";
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            msg.as_ptr() as *const libc::c_void,
            msg.len(),
        );
    }
    let _ = sig;
}

#[cfg(any(unix, windows))]
pub(crate) fn daemon_termination_requested() -> bool {
    DAEMON_TERMINATION_REQUESTED.load(Ordering::Acquire)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn daemon_termination_requested() -> bool {
    false
}

#[cfg(unix)]
fn install_termination_signal_handlers(socket_path: &Path, status_path: &Path) -> Result<()> {
    let _socket_cstr = CString::new(socket_path.as_os_str().as_bytes())
        .context("daemon socket path contained an interior NUL")?;
    let _status_cstr = CString::new(status_path.as_os_str().as_bytes())
        .context("daemon status path contained an interior NUL")?;

    DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
    for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: sigaction is the documented POSIX API for installing signal
        // handlers; we pass a zero-initialized struct, our handler pointer,
        // and an empty signal mask. Failure returns -1 and sets errno.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_termination_signal as *const () as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            // Intentionally no SA_RESTART: accept must return EINTR so the
            // ordinary daemon loop can observe the flag and run cleanup.
            sa.sa_flags = 0;
            if libc::sigaction(sig, &sa, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error())
                    .with_context(|| format!("failed to install signal handler for signal {sig}"));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn install_daemon_panic_hook(coven_home: &Path) {
    let coven_home = coven_home.to_path_buf();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Capture the panic location and payload before any potentially
        // failing IO so the original message always lands on stderr.
        prev(info);
        let backtrace = std::backtrace::Backtrace::force_capture();
        let payload = format!(
            "daemon panic: {info}\nbacktrace:\n{backtrace}\n----------------------------------------"
        );
        append_daemon_recovery_log(&coven_home, &payload);
        // Only the serving owner's ShutdownGuard may clear these paths.
        // A worker-thread panic need not end the daemon, and during unwinding
        // retained mobile ownership must quiesce before status is removed.
        // Abort leaves recoverable stale metadata rather than hiding live work.
    }));
}

/// Path of the serve-lifetime single-writer lock. Distinct from the
/// `daemon.lock` *lifecycle* lock that `ensure_background_server` holds only
/// across a start/stop — this one is held by the `serve` process for its entire
/// life, so it must be a separate file or the two would deadlock at startup.
pub(crate) fn daemon_serve_lock_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon-serve.lock")
}

/// Acquire an exclusive, process-lifetime advisory lock so at most one `serve`
/// process ever runs against a given Coven home.
///
/// `ensure_background_server` already serializes `daemon start`/`stop` and reports
/// unreachable duplicates without signaling stale PIDs — but a
/// `coven daemon serve` run *directly* (e.g. from a dev build) bypasses all of
/// that. The socket-takeover guard in
/// `bind_api_socket` only refuses a *healthy* incumbent that answers `/health`;
/// a daemon that is alive but wedged would have its socket reclaimed, leaving
/// two processes writing one SQLite store — the loser then fails the
/// `events_fts` backfill with "database is locked". This OS lock is independent
/// of socket health and of the start path: a live incumbent still holds it, so a
/// duplicate fails fast with a clear message. The OS releases the advisory lock
/// when the file closes — normal exit, panic, or termination — so it never
/// wedges shut.
fn try_acquire_serve_lock(coven_home: &Path) -> Result<Option<std::fs::File>> {
    ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let path = daemon_serve_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file(&path)
        .with_context(|| format!("failed to open serve lock {}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to acquire serve lock {}", path.display()))
        }
    }
}

fn try_acquire_serve_lock_in(
    coven_home: &Path,
    home_dir: &cap_std::fs::Dir,
) -> Result<Option<std::fs::File>> {
    let path = daemon_serve_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file_in(home_dir, "daemon-serve.lock", &path)
        .with_context(|| format!("failed to open serve lock {}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("failed to acquire serve lock {}", path.display()))
        }
    }
}

pub(crate) struct ResetDaemonGuard {
    _lifecycle: DaemonLifecycleLock,
    _serve: std::fs::File,
    #[cfg(windows)]
    _pipes: Vec<interprocess::local_socket::Listener>,
}

/// Exclude daemon lifecycle changes for the duration of reset and detect a
/// daemon started by an older CLI that does not hold the repository state lock.
pub(crate) fn try_acquire_reset_guard(
    coven_home: &Path,
    home_dir: &cap_std::fs::Dir,
) -> Result<Option<ResetDaemonGuard>> {
    let Some(lifecycle) = try_acquire_daemon_lifecycle_lock_in(coven_home, home_dir)? else {
        return Ok(None);
    };
    let Some(serve) = try_acquire_serve_lock_in(coven_home, home_dir)? else {
        return Ok(None);
    };
    #[cfg(unix)]
    {
        // Reset must fail closed if an owner-credential probe cannot establish
        // that the socket is unoccupied. This also preserves the historical
        // daemon-active result for legacy listeners with weaker socket modes.
        match unix_daemon_transport_is_occupied(coven_home) {
            Ok(false) => {}
            Ok(true) | Err(_) => return Ok(None),
        }
    }
    #[cfg(windows)]
    let Some(pipes) = try_reserve_windows_daemon_pipes(coven_home)?
    else {
        return Ok(None);
    };
    Ok(Some(ResetDaemonGuard {
        _lifecycle: lifecycle,
        _serve: serve,
        #[cfg(windows)]
        _pipes: pipes,
    }))
}

#[cfg(unix)]
fn unix_daemon_transport_is_occupied(coven_home: &Path) -> Result<bool> {
    unix_daemon_transport_is_occupied_with_timeout(coven_home, Duration::from_secs(2))
}

#[cfg(unix)]
fn unix_daemon_transport_is_occupied_with_timeout(
    coven_home: &Path,
    timeout: Duration,
) -> Result<bool> {
    let socket_path = daemon_socket_path(coven_home);
    match coven_client::probe_unix_daemon_health(coven_home, timeout) {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(error) => Err(anyhow::anyhow!("{error}")).with_context(|| {
            format!(
                "failed to determine whether daemon socket {} is occupied",
                socket_path.display()
            )
        }),
    }
}

#[cfg(any(windows, test))]
fn reserve_windows_pipe_identities<N, T, F>(
    pipe_names: &[N],
    mut reserve: F,
) -> Result<Option<Vec<T>>>
where
    N: AsRef<str>,
    F: FnMut(&str) -> Result<Option<T>>,
{
    let mut reservations = Vec::with_capacity(pipe_names.len());
    for pipe_name in pipe_names {
        let Some(reservation) = reserve(pipe_name.as_ref())? else {
            return Ok(None);
        };
        reservations.push(reservation);
    }
    Ok(Some(reservations))
}

#[cfg(windows)]
fn try_reserve_windows_daemon_pipes(
    coven_home: &Path,
) -> Result<Option<Vec<interprocess::local_socket::Listener>>> {
    use interprocess::{
        local_socket::{prelude::*, GenericNamespaced, ListenerOptions},
        os::windows::local_socket::ListenerOptionsExt,
    };

    let pipe_names = coven_client::supported_windows_pipe_names(coven_home)
        .context("failed to derive reset pipe reservation names")?;
    reserve_windows_pipe_identities(&pipe_names, |pipe_name| {
        let name = pipe_name
            .to_ns_name::<GenericNamespaced>()
            .context("failed to create reset pipe reservation name")?;
        let security_descriptor = owner_only_pipe_security_descriptor()?;
        match ListenerOptions::new()
            .name(name)
            .security_descriptor(security_descriptor)
            .create_sync()
        {
            Ok(listener) => Ok(Some(listener)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(error)
                .with_context(|| format!("failed to reserve Windows daemon pipe {pipe_name}")),
        }
    })
}

pub(crate) fn acquire_serve_lock(coven_home: &Path) -> Result<std::fs::File> {
    try_acquire_serve_lock(coven_home)?.ok_or_else(|| {
        anyhow::anyhow!(
            "another Coven daemon is already serving this home (holds {}); refusing to start a \
             second daemon, which would contend for the SQLite store",
            daemon_serve_lock_path(coven_home).display()
        )
    })
}

#[derive(Clone, Copy)]
enum StartupCheckpoint {
    StorePhase(crate::store::StoreInitializationPhase),
    DaemonStoreBegin,
    StoreInitializeBegin,
    StoreInitializeEnd,
    HubIdentityReady,
    HubStatusReturned,
    StorageHealthReturned,
    StoreCloseBegin,
    DaemonStoreEnd,
    StatusPublicationBegin,
    StatusPublicationEnd,
    // Runtime end markers observe call return, not completion of background
    // work or success of best-effort recovery. Existing failures retain their
    // original handling; authenticated health remains the readiness contract.
    RuntimeInitializeBegin,
    OrphanedSessionsEnd,
    StaleCreatedSessionsEnd,
    AfsRecoveryEnd,
    SessionRuntimeEnd,
    ThreadsSchedulerEnd,
    MaintenanceSchedulerEnd,
    LivenessSweeperEnd,
    AutomationsSchedulerEnd,
    MobileGatewayEnd,
    ApiAcceptLoopEnter,
}

impl StartupCheckpoint {
    fn label(self) -> &'static str {
        match self {
            Self::StorePhase(phase) => match phase {
                crate::store::StoreInitializationPhase::ConnectionOpened => {
                    "store-connection-opened"
                }
                crate::store::StoreInitializationPhase::ConnectionConfigured => {
                    "store-connection-configured"
                }
                crate::store::StoreInitializationPhase::WardClassified => "store-ward-classified",
                crate::store::StoreInitializationPhase::WardComplete => "store-ward-complete",
                crate::store::StoreInitializationPhase::RuntimeFailureClassComplete => {
                    "store-runtime-failure-class-complete"
                }
                crate::store::StoreInitializationPhase::RuntimeComplete => "store-runtime-complete",
                crate::store::StoreInitializationPhase::MainLockAcquired => {
                    "store-main-lock-acquired"
                }
                crate::store::StoreInitializationPhase::MainSchemaComplete => {
                    "store-main-schema-complete"
                }
                crate::store::StoreInitializationPhase::CommitComplete => "store-commit-complete",
            },
            Self::DaemonStoreBegin => "daemon-store-begin",
            Self::StoreInitializeBegin => "store-initialize-begin",
            Self::StoreInitializeEnd => "store-initialize-end",
            Self::HubIdentityReady => "hub-identity-ready",
            Self::HubStatusReturned => "hub-status-returned",
            Self::StorageHealthReturned => "storage-health-returned",
            Self::StoreCloseBegin => "store-close-begin",
            Self::DaemonStoreEnd => "daemon-store-end",
            Self::StatusPublicationBegin => "status-publication-begin",
            Self::StatusPublicationEnd => "status-publication-end",
            Self::RuntimeInitializeBegin => "runtime-initialize-begin",
            Self::OrphanedSessionsEnd => "orphaned-sessions-end",
            Self::StaleCreatedSessionsEnd => "stale-created-sessions-end",
            Self::AfsRecoveryEnd => "afs-recovery-end",
            Self::SessionRuntimeEnd => "session-runtime-end",
            Self::ThreadsSchedulerEnd => "threads-scheduler-end",
            Self::MaintenanceSchedulerEnd => "maintenance-scheduler-end",
            Self::LivenessSweeperEnd => "liveness-sweeper-end",
            Self::AutomationsSchedulerEnd => "automations-scheduler-end",
            Self::MobileGatewayEnd => "mobile-gateway-end",
            Self::ApiAcceptLoopEnter => "api-accept-loop-enter",
        }
    }
}

struct StartupCheckpointObserver {
    started: Instant,
    previous_append_end: Instant,
    completed_appends: Duration,
}

impl StartupCheckpointObserver {
    fn new(started: Instant) -> Self {
        Self {
            started,
            previous_append_end: started,
            completed_appends: Duration::ZERO,
        }
    }

    fn append(&mut self, coven_home: &Path, phase: StartupCheckpoint) {
        self.append_with(phase, Instant::now, |message| {
            append_daemon_recovery_log(coven_home, message);
        });
    }

    fn append_with(
        &mut self,
        phase: StartupCheckpoint,
        mut now: impl FnMut() -> Instant,
        write: impl FnOnce(&str),
    ) {
        let observed = now();
        write(&format!(
            "startup_checkpoint phase={} elapsed_ms={} prior_observer_ms={} interval_us={}",
            phase.label(),
            observed.saturating_duration_since(self.started).as_millis(),
            self.completed_appends.as_millis(),
            observed
                .saturating_duration_since(self.previous_append_end)
                .as_micros(),
        ));
        // Includes formatting, lock/file operations, and scheduling during prior
        // checkpoint appends. A visible line does not prove its own append returned.
        let append_end = now();
        self.completed_appends += append_end.saturating_duration_since(observed);
        // This interval excludes completed observer appends, not descheduling
        // between checkpoints; it is wall time, not SQLite or kernel CPU time.
        self.previous_append_end = append_end;
    }
}

fn write_startup_status(coven_home: &Path, status: &DaemonStatus) -> Result<()> {
    let mut observer = StartupCheckpointObserver::new(Instant::now());
    observer.append(coven_home, StartupCheckpoint::StatusPublicationBegin);
    write_status(coven_home, status)?;
    observer.append(coven_home, StartupCheckpoint::StatusPublicationEnd);
    Ok(())
}

/// The daemon's initialization connection, still open.
///
/// Closing the last connection to a WAL store checkpoints the WAL into the
/// main file, which after startup holds the whole schema initialization. On a
/// contended hosted Windows disk that checkpoint took about 3.5 s of the 5 s
/// readiness budget (#1227, #1566), so the daemon keeps this connection open
/// through recovery and scheduler start and closes it on its own thread once
/// the accept loop runs. Every commit is already durable in the WAL, so when
/// the checkpoint runs does not change durability. If a request connection is
/// open when this one closes, SQLite leaves the checkpoint to the last
/// connection that closes later. Dropping an unclosed store closes it on the
/// dropping thread, which is what a startup that fails before readiness does.
struct StartupStore {
    conn: Option<rusqlite::Connection>,
    observer: StartupCheckpointObserver,
    coven_home: PathBuf,
    /// The store's Ward-audit WAL limit, read at startup.
    wal_limit_bytes: u64,
}

impl StartupStore {
    /// Closes the connection on this thread, reporting a close failure.
    #[cfg(test)]
    fn close(mut self) -> Result<()> {
        self.close_now()
    }

    /// Closes the connection on a detached thread, so readiness never waits
    /// for the startup checkpoint. A close failure can then only be logged.
    fn close_after_readiness(self) {
        self.close_after_readiness_with(|| {});
    }

    fn close_after_readiness_with(mut self, before_close: impl FnOnce() + Send + 'static) {
        // Ward-audit admission truncates a WAL past its limit before admitting a
        // write, and that truncate fails while this checkpoint runs. A WAL
        // already past the limit, as a large migration can leave, is therefore
        // checkpointed here, before the accept loop serves requests, as startup
        // did before #1227.
        let wal = self.coven_home.join("coven.sqlite3-wal");
        if std::fs::metadata(&wal).map_or(0, |metadata| metadata.len()) >= self.wal_limit_bytes {
            before_close();
            if let Err(error) = self.close_now() {
                append_daemon_recovery_log(&self.coven_home, &format!("{error:#}"));
            }
            return;
        }
        let coven_home = self.coven_home.clone();
        let spawned = std::thread::Builder::new()
            .name("coven-startup-store-close".to_owned())
            .spawn(move || {
                before_close();
                let mut store = self;
                if let Err(error) = store.close_now() {
                    append_daemon_recovery_log(
                        &store.coven_home,
                        &format!("startup store close after readiness failed: {error:#}"),
                    );
                }
            });
        if let Err(error) = spawned {
            // The unspawned closure, and the store in it, was dropped above,
            // which closed the connection on this thread.
            append_daemon_recovery_log(
                &coven_home,
                &format!("startup store closed on the accept thread: no close thread: {error}"),
            );
        }
    }

    /// Closes the connection before a startup failure is recorded. The launching
    /// CLI reports the failure as soon as it is recorded, and an operator can
    /// start another daemon at once; that daemon must not find this one still
    /// checkpointing under the serve lock and refuse to start.
    fn close_before_reporting_failure(&mut self) {
        if let Err(error) = self.close_now() {
            append_daemon_recovery_log(&self.coven_home, &format!("{error:#}"));
        }
    }

    fn close_now(&mut self) -> Result<()> {
        let Some(conn) = self.conn.take() else {
            return Ok(());
        };
        let closed =
            close_startup_store(conn, |phase| self.observer.append(&self.coven_home, phase));
        // The synthetic power-loss fixture refuses a baseline until the
        // startup checkpoint above can no longer run.
        #[cfg(feature = "threads-test-clock")]
        crate::ward_power_loss_fixture::note_startup_store_closed(&self.coven_home);
        closed
    }
}

impl Drop for StartupStore {
    fn drop(&mut self) {
        if let Err(error) = self.close_now() {
            append_daemon_recovery_log(&self.coven_home, &format!("{error:#}"));
        }
    }
}

fn initialize_daemon_store(coven_home: &Path) -> Result<StartupStore> {
    let mut observer = StartupCheckpointObserver::new(Instant::now());
    let conn = initialize_daemon_store_with_observer(coven_home, |phase| {
        observer.append(coven_home, phase);
    })?;
    let wal_limit_bytes = conn
        .query_row(
            "SELECT wal_limit_bytes FROM coven_ward_audit_capacity WHERE singleton = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .ok()
        .and_then(|limit| u64::try_from(limit).ok())
        .unwrap_or(crate::store::WARD_AUDIT_WAL_LIMIT_BYTES);
    Ok(StartupStore {
        conn: Some(conn),
        observer,
        coven_home: coven_home.to_path_buf(),
        wal_limit_bytes,
    })
}

fn initialize_daemon_store_with_observer(
    coven_home: &Path,
    mut observe: impl FnMut(StartupCheckpoint),
) -> Result<rusqlite::Connection> {
    observe(StartupCheckpoint::DaemonStoreBegin);
    let store_path = coven_home.join("coven.sqlite3");
    observe(StartupCheckpoint::StoreInitializeBegin);
    let conn = crate::store::open_store_with_initialization_observer(&store_path, |phase| {
        observe(StartupCheckpoint::StorePhase(phase));
    })?;
    observe(StartupCheckpoint::StoreInitializeEnd);
    crate::hub::initialize_hub_identity(&conn)
        .context("failed to initialize hub identity during daemon startup")?;
    observe(StartupCheckpoint::HubIdentityReady);
    if let Err(error) = crate::hub::refresh_status_snapshot_from_connection(coven_home, &conn) {
        append_daemon_recovery_log(
            coven_home,
            &format!("hub status snapshot refresh failed during daemon startup: {error:#}"),
        );
    }
    observe(StartupCheckpoint::HubStatusReturned);
    if let Err(error) =
        crate::store::refresh_storage_health_snapshot_from_connection(coven_home, &conn, None)
    {
        append_daemon_recovery_log(
            coven_home,
            &format!("storage health snapshot refresh failed during daemon startup: {error:#}"),
        );
        if let Err(cache_error) = crate::store::cache_unavailable_storage_health(coven_home, None) {
            append_daemon_recovery_log(
                coven_home,
                &format!(
                    "failed to cache unavailable storage health during daemon startup: \
                     {cache_error:#}"
                ),
            );
        }
    }
    observe(StartupCheckpoint::StorageHealthReturned);
    // Writable connections commit with `synchronous = NORMAL`, so a commit is
    // on disk only once the WAL is synced. The checkpoint that used to run
    // here did that before readiness; it now runs after readiness, so sync the
    // WAL itself. What readiness exposes, such as a fresh home's hub identity,
    // then survives an OS crash or power loss, without the page copy.
    crate::store::sync_wal(&store_path)?;
    Ok(conn)
}

/// The one final close of the startup store, normally after readiness (see
/// [`StartupStore`]).
fn close_startup_store(
    conn: rusqlite::Connection,
    mut observe: impl FnMut(StartupCheckpoint),
) -> Result<()> {
    observe(StartupCheckpoint::StoreCloseBegin);
    // After readiness, request and scheduler connections are usually open, so
    // this close is not the last and would leave the initialization frames for
    // whichever close comes last, possibly a graceful `daemon stop`. A PASSIVE
    // checkpoint moves them now and never waits on or blocks readers and
    // writers. It is advisory: a busy or failed attempt leaves the frames to a
    // later checkpoint, as before.
    let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
    conn.close()
        .map_err(|(_, error)| error)
        .context("failed to close Coven startup store")?;
    observe(StartupCheckpoint::DaemonStoreEnd);
    Ok(())
}

/// Wake on a queued connection without losing the bounded termination check
/// when a signal reaches another thread. Keep accept nonblocking because
/// readiness can go stale. A polling failure falls back to the old backoff.
#[cfg(unix)]
fn wait_for_api_connection(listener: &impl std::os::fd::AsFd) -> bool {
    use rustix::event::{poll, PollFd, PollFlags, Timespec};

    const INTERVAL: std::time::Duration = std::time::Duration::from_millis(25);
    let timeout = Timespec::try_from(INTERVAL).expect("25 ms fits in a timespec");
    let mut fds = [PollFd::new(listener, PollFlags::IN)];
    match poll(&mut fds, Some(&timeout)) {
        Ok(0) | Err(rustix::io::Errno::INTR) => false,
        Ok(_) if fds[0].revents().contains(PollFlags::IN) => true,
        _ => {
            std::thread::sleep(INTERVAL);
            false
        }
    }
}

#[cfg(unix)]
pub fn serve_forever(
    coven_home: &Path,
    started_at: String,
    tcp_addr: Option<&str>,
    allowed_hosts: &[String],
) -> Result<()> {
    use std::sync::Arc;
    let canonical_home = canonical_lifecycle_home(coven_home)?;
    let coven_home = canonical_home.as_path();
    // `--allow-host` only widens the TCP guard; it is meaningless without `--tcp`.
    // Warn rather than fail so a stray flag doesn't take the daemon down.
    if !allowed_hosts.is_empty() && tcp_addr.is_none() {
        eprintln!("coven daemon: --allow-host has no effect without --tcp; ignoring");
    }
    // First thing, before touching the socket or the store: take the
    // single-writer serve lock and hold it for the whole process lifetime. It
    // is the authoritative guard against two daemons writing one SQLite store —
    // catching the wedged-but-alive incumbent the socket guard can't, and the
    // direct `daemon serve` path that bypasses ensure_background_server.
    let serve_lock = acquire_serve_lock(coven_home)?;
    // Synthetic fixture builds only: observe store syncs before the first open.
    #[cfg(feature = "threads-test-clock")]
    crate::ward_power_loss_fixture::activate_for_daemon(coven_home)?;
    let status = DaemonStatus {
        pid: std::process::id(),
        started_at: started_at.clone(),
        socket: daemon_socket_path(coven_home)
            .to_str()
            .context(
                "canonical Coven daemon socket is not valid UTF-8; daemon status JSON requires \
                 UTF-8 paths",
            )?
            .to_owned(),
        process_creation_time: None,
    };
    let mut startup_store = initialize_daemon_store(coven_home)
        .inspect_err(|error| startup_failure::record_store_failure(coven_home, &status, error))?;
    let socket_path = daemon_socket_path(coven_home);
    let status_path = daemon_status_path(coven_home);
    // Install the shutdown hooks before anything else that can fail: a panic
    // during recovery or bind would otherwise leave a socket file behind.
    install_daemon_panic_hook(coven_home);
    install_termination_signal_handlers(&socket_path, &status_path)?;
    // Acquire the socket BEFORE claiming any on-disk daemon state. bind_api_socket
    // refuses to take over a socket a healthy daemon already owns; if it bails we
    // must not yet have written daemon.json or armed the ShutdownGuard, or the
    // guard would delete the incumbent's status file and unlink its live socket on
    // our way out — re-orphaning the very daemon we declined to replace.
    let unix_listener = bind_api_socket(coven_home)?;
    // A process-directed signal may be delivered to any daemon thread, not
    // necessarily the one blocked in accept(2). Nonblocking accept gives the
    // main loop a bounded opportunity to observe the signal-safe flag even in
    // that case; the explicit EINTR branch below remains the prompt path when
    // the accepting thread receives the signal itself.
    unix_listener
        .set_nonblocking(true)
        .context("failed to configure interruptible Unix API listener")?;
    write_startup_status(coven_home, &status)?;
    let shutdown_guard = ShutdownGuard {
        socket_path: socket_path.clone(),
        status_path: status_path.clone(),
        pid: status.pid,
    };
    let retained_mobile_owner = crate::mobile_memory::gateway::process::RetainedOwnerGuard;
    let tcp_listener = if let Some(addr) = tcp_addr {
        let listener = bind_tcp_listener(addr)?;
        listener
            .set_nonblocking(true)
            .context("failed to configure interruptible TCP API listener")?;
        Some(listener)
    } else {
        None
    };
    append_daemon_recovery_log(
        coven_home,
        &format!(
            "daemon starting pid={} socket={}",
            std::process::id(),
            socket_path.display()
        ),
    );
    // A published status/socket precedes runtime initialization and is not
    // readiness. Measure this interval separately from store/publication work.
    let mut startup = StartupCheckpointObserver::new(Instant::now());
    startup.append(coven_home, StartupCheckpoint::RuntimeInitializeBegin);
    recover_orphaned_sessions(coven_home, &started_at)?;
    startup.append(coven_home, StartupCheckpoint::OrphanedSessionsEnd);
    recover_stale_created_sessions(coven_home, &started_at)?;
    startup.append(coven_home, StartupCheckpoint::StaleCreatedSessionsEnd);
    recover_orphaned_afs_mounts(coven_home);
    startup.append(coven_home, StartupCheckpoint::AfsRecoveryEnd);
    let _ = crate::coven_calls::reconcile_copy_at_start(coven_home);
    recover_stale_scoped_read_channels(coven_home);
    recover_stale_scoped_launch_folders(coven_home);
    let runtime = Arc::new(LiveSessionRuntime::try_with_coven_home(
        coven_home.to_path_buf(),
    )?);
    startup.append(coven_home, StartupCheckpoint::SessionRuntimeEnd);
    start_threads_proposal_scheduler(coven_home)?;
    startup.append(coven_home, StartupCheckpoint::ThreadsSchedulerEnd);
    start_store_maintenance_scheduler(coven_home)?;
    startup.append(coven_home, StartupCheckpoint::MaintenanceSchedulerEnd);
    start_session_liveness_sweeper(coven_home, &runtime)?;
    startup.append(coven_home, StartupCheckpoint::LivenessSweeperEnd);
    let mut automations_scheduler =
        crate::automations::daemon_tick::start_automations_scheduler(coven_home, runtime.clone())?;
    startup.append(coven_home, StartupCheckpoint::AutomationsSchedulerEnd);
    let mut mobile_gateway =
        match crate::mobile_memory::gateway::start_mobile_gateway_for_daemon(coven_home) {
            Ok(worker) => worker,
            Err(error) => {
                let deadline =
                    crate::mobile_memory::gateway::process::startup_cleanup_deadline(&error)
                        .unwrap_or_else(|| Instant::now() + Duration::from_millis(1800));
                automations_scheduler.request_shutdown();
                let runtime_cleanup = runtime.shutdown_all_until(deadline);
                let scheduler_cleanup = automations_scheduler.shutdown_and_join_until(deadline);
                startup_store.close_before_reporting_failure();
                startup_failure::record(coven_home, &status, &error);
                // Preserve source/configuration/cancellation error types even when
                // another cleanup guard also failed. Existing retained ownership
                // still prevents metadata removal or daemon exit without proof.
                let error = match runtime_cleanup {
                    Ok(()) => error,
                    Err(cleanup) => {
                        error.context(format!("startup session cleanup failed: {cleanup:#}"))
                    }
                };
                return Err(match scheduler_cleanup {
                    Ok(()) => error,
                    Err(cleanup) => {
                        error.context(format!("startup scheduler cleanup failed: {cleanup:#}"))
                    }
                });
            }
        };
    startup.append(coven_home, StartupCheckpoint::MobileGatewayEnd);

    let (tcp_thread, active_tcp_connection) = if let Some(tcp_listener) = tcp_listener {
        let tcp_home = coven_home.to_path_buf();
        let tcp_status = status.clone();
        let tcp_runtime = Arc::clone(&runtime);
        let tcp_allowed_hosts: Vec<String> = allowed_hosts.to_vec();
        let active_tcp_connection = Arc::new(Mutex::new(
            std::collections::HashMap::<u64, TcpStream>::new(),
        ));
        let active_tcp_for_thread = Arc::clone(&active_tcp_connection);
        // TCP accept errors are logged and the loop continues — misbehaving
        // network clients should not bring down the daemon. The Unix loop
        // below uses the same strategy: a single malformed local request must
        // not orphan the socket file (see #197).
        let thread = Some(
            std::thread::Builder::new()
                .name("coven-tcp-api".into())
                .spawn(move || {
                    let tcp_workers = worker_pool::WorkerPool::new(
                        "coven-tcp-request",
                        worker_pool::DEFAULT_MAX_WORKERS,
                        worker_pool::DEFAULT_IDLE_TIMEOUT,
                    );
                    let mut connection_id = 0_u64;
                    while !daemon_termination_requested() {
                        let stream = match tcp_listener.accept() {
                            Ok((stream, _)) => stream,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                wait_for_api_connection(&tcp_listener);
                                continue;
                            }
                            Err(error) => {
                                eprintln!("coven daemon: TCP connection error: {error:#}");
                                std::thread::sleep(std::time::Duration::from_millis(100));
                                continue;
                            }
                        };
                        if daemon_termination_requested() {
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                            break;
                        }
                        let cancellation = match stream.try_clone() {
                            Ok(cancellation) => cancellation,
                            Err(error) => {
                                eprintln!(
                                    "coven daemon: failed to retain TCP shutdown handle: {error:#}"
                                );
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                continue;
                            }
                        };
                        let id = connection_id;
                        connection_id = connection_id.wrapping_add(1);
                        {
                            let mut active = active_tcp_for_thread
                                .lock()
                                .unwrap_or_else(|p| p.into_inner());
                            if active.len() >= 64 {
                                let _ = stream.shutdown(std::net::Shutdown::Both);
                                continue;
                            }
                            active.insert(id, cancellation);
                        }
                        let home = tcp_home.clone();
                        let status = tcp_status.clone();
                        let runtime = Arc::clone(&tcp_runtime);
                        let hosts = tcp_allowed_hosts.clone();
                        let active = Arc::clone(&active_tcp_for_thread);
                        let spawned = tcp_workers.execute(move || {
                            let active_for_keep_alive = Arc::clone(&active);
                            let can_keep_alive = || {
                                !daemon_termination_requested()
                                    && active_for_keep_alive
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .len()
                                        < TCP_KEEP_ALIVE_PRESSURE_THRESHOLD
                            };
                            let result = serve_accepted_tcp_connection_with_keep_alive(
                                stream,
                                &home,
                                Some(status),
                                runtime.as_ref(),
                                &hosts,
                                &can_keep_alive,
                            );
                            active.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
                            if let Err(error) = result {
                                if !is_client_disconnect(&error) {
                                    eprintln!("coven daemon: TCP connection error: {error:#}");
                                }
                            }
                        });
                        if let Err(error) = spawned {
                            active_tcp_for_thread
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .remove(&id);
                            eprintln!("coven daemon: failed to spawn TCP handler: {error:#}");
                        }
                    }
                })
                .context("failed to spawn TCP API thread")?,
        );
        (thread, Some(active_tcp_connection))
    } else {
        (None, None)
    };

    // Handle each accepted connection on its own thread. The Unix accept loop
    // used to be serial — accept, then run the handler to completion before
    // accepting again — so one slow handler (a blocking session spawn, a stuck
    // filesystem op) stalled *every* subsequent request: the socket kept
    // accepting but nothing got answered, and polling clients piled up "broken
    // pipe" as they timed out. Threading the handlers fixes that. It is safe by
    // construction: the TCP path and these handlers already share one
    // `Arc<LiveSessionRuntime>`, so request handling is already concurrency-safe
    // (TCP + Unix have always run at the same time).
    //
    // In-flight handlers are capped; excess connections are closed so a flood
    // cannot spawn unbounded threads or pin the accept loop with a stream. Per-connection
    // errors stay isolated (logged, loop continues) so one malformed request
    // can't bring the daemon down or orphan the socket.
    let slots = Arc::new(slots::Slots::default());
    let unix_workers = worker_pool::WorkerPool::new(
        "coven-unix-api",
        worker_pool::DEFAULT_MAX_WORKERS,
        worker_pool::DEFAULT_IDLE_TIMEOUT,
    );
    let shutdown_connections = Arc::new(Mutex::new(Vec::<UnixStream>::new()));
    // Entry alone does not prove authenticated health or readiness.
    startup.append(coven_home, StartupCheckpoint::ApiAcceptLoopEnter);
    startup_store.close_after_readiness();
    loop {
        if daemon_termination_requested() {
            break;
        }
        let (stream, _) = match unix_listener.accept() {
            Ok(pair) => pair,
            Err(error)
                if error.kind() == std::io::ErrorKind::Interrupted
                    && daemon_termination_requested() =>
            {
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                slots.drained();
                wait_for_api_connection(&unix_listener);
                continue;
            }
            Err(error) => {
                eprintln!("coven daemon: unix accept error: {error:#}");
                append_daemon_recovery_log(coven_home, &format!("unix accept error: {error:#}"));
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
        };
        let conn_status = Some(status.clone());

        let Some(permit) = slots.acquire() else {
            drop(stream);
            continue;
        };
        if daemon_termination_requested() {
            break;
        }
        let conn_home = coven_home.to_path_buf();
        let conn_runtime = Arc::clone(&runtime);
        let conn_shutdown_connections = Arc::clone(&shutdown_connections);
        let conn_slots = Arc::clone(&slots);
        let spawn_result = unix_workers.execute(move || {
            let can_keep_alive =
                || !daemon_termination_requested() && !conn_slots.is_under_pressure();
            match serve_accepted_connection_with_keep_alive(
                stream,
                &conn_home,
                conn_status,
                conn_runtime.as_ref(),
                &can_keep_alive,
            ) {
                Ok(Some(stream)) => {
                    permit.charge_shutdown();
                    retain_shutdown_connection(&conn_shutdown_connections, stream);
                }
                Ok(None) => {}
                Err(error) => {
                    if !is_client_disconnect(&error) {
                        eprintln!("coven daemon: unix connection error: {error:#}");
                        append_daemon_recovery_log(
                            &conn_home,
                            &format!("unix connection error: {error:#}"),
                        );
                    }
                }
            }
        });
        if let Err(error) = spawn_result {
            eprintln!("coven daemon: failed to spawn unix handler thread: {error:#}");
            append_daemon_recovery_log(
                coven_home,
                &format!("failed to spawn unix handler thread: {error:#}"),
            );
        }
    }

    // Close admission and terminate process trees before waiting on any
    // transport worker. In particular, a TCP client may have sent only part of
    // a request and be sitting inside a 30-second socket read; the documented
    // daemon-stop budget is two seconds, so shutdown must not wait for that
    // client before it kills live sessions.
    // One absolute budget includes session, scheduler, TCP and mobile cleanup.
    // Leave room for accept-loop observation and the stop controller's polling.
    let shutdown_deadline = Instant::now() + slots.cleanup_budget();
    if let Some(worker) = &mobile_gateway {
        worker.request_shutdown();
    }
    let scheduler_shutdown_deadline = Instant::now() + Duration::from_millis(250);
    automations_scheduler.request_shutdown();
    let runtime_shutdown = runtime
        .shutdown_all_until(shutdown_deadline)
        .context("failed to terminate live sessions during daemon shutdown");
    let scheduler_shutdown = automations_scheduler.finish_shutdown(scheduler_shutdown_deadline);
    let tcp_shutdown = if let Some(tcp_thread) = tcp_thread {
        if let Some(active) = active_tcp_connection.as_ref() {
            cancel_active_tcp_connection(active);
        }
        let deadline = (Instant::now() + Duration::from_millis(250)).min(shutdown_deadline);
        while !tcp_thread.is_finished() && Instant::now() < deadline {
            if let Some(active) = active_tcp_connection.as_ref() {
                cancel_active_tcp_connection(active);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if tcp_thread.is_finished() {
            tcp_thread
                .join()
                .map_err(|_| anyhow::anyhow!("TCP API thread panicked during daemon shutdown"))
        } else {
            // Dropping JoinHandle detaches only this already-cancelled worker.
            // The daemon process exits immediately after serve_forever returns,
            // so it cannot outlive the process or retain live-session ownership.
            eprintln!(
                "coven daemon: TCP API worker did not stop within 250 ms; detaching for process exit"
            );
            Ok(())
        }
    } else {
        Ok(())
    };
    if let Some(active) = active_tcp_connection.as_ref() {
        // Also close workers registered between the first cancellation and
        // the accept loop observing termination.
        cancel_active_tcp_connection(active);
    }
    let mobile_shutdown = mobile_gateway
        .as_mut()
        .map(|worker| worker.shutdown_until(shutdown_deadline))
        .unwrap_or(Ok(()));
    let shutdown_result = scheduler_shutdown
        .and(runtime_shutdown)
        .and(tcp_shutdown)
        .and(mobile_shutdown);
    drop(mobile_gateway);
    // Preserve status and the serving lock until every retained child exits.
    drop(retained_mobile_owner);
    drop(unix_listener);
    drop(shutdown_guard);
    drop(serve_lock);
    match shutdown_connections.lock() {
        Ok(mut connections) => connections.clear(),
        Err(poisoned) => poisoned.into_inner().clear(),
    }
    shutdown_result
}

#[cfg(unix)]
fn retain_shutdown_connection(connections: &Mutex<Vec<UnixStream>>, stream: UnixStream) {
    match connections.lock() {
        Ok(mut connections) => connections.push(stream),
        Err(poisoned) => poisoned.into_inner().push(stream),
    }
    DAEMON_TERMINATION_REQUESTED.store(true, Ordering::Release);
}

#[cfg(unix)]
fn cancel_active_tcp_connection(active: &Mutex<std::collections::HashMap<u64, TcpStream>>) {
    let mut active = active.lock().unwrap_or_else(|p| p.into_inner());
    for (_, stream) in active.drain() {
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

/// Whether `handle_http_stream` runs its CSRF/DNS-rebinding guard, and if so
/// which non-loopback hosts it tolerates. The Unix socket is filesystem-gated
/// and skips the check (`Disabled`); the TCP transport enforces loopback plus
/// the operator's `--allow-host` allowlist (`Loopback`).
#[derive(Clone, Copy)]
enum HostGuard<'a> {
    Disabled,
    // Outside tests only the unix TCP transport constructs this; other
    // targets still match on it so the dispatch rules stay shared.
    #[cfg_attr(not(unix), allow(dead_code))]
    Loopback {
        allowed_hosts: &'a [String],
    },
}

/// Proof that a request was accepted on the daemon's owner-gated local IPC
/// socket (`HostGuard::Disabled`, which the filesystem gates).
///
/// `RequestAuthority::OwnerLocalIpc` is a `Copy` value that any code can
/// write, and the in-process API entry points default to it. A route that acts
/// as the owner, such as the outcome-unknown close, requires this proof
/// instead. Its field is private to this module and it is neither `Clone` nor
/// `Copy`, so safe code outside this module cannot make one: not the
/// reconciler, not an in-process caller (coven#1951 review I1). Code inside
/// this module can, and so can unsafe code anywhere. A source test beside the
/// owner close pins the spelling of every line under `src/` that names this
/// type; it is a tripwire for ordinary edits, not a proof.
pub(crate) struct OwnerIpcConnection {
    _accepted_on_owner_socket: (),
}

impl OwnerIpcConnection {
    fn accepted(guard: HostGuard<'_>) -> Option<Self> {
        matches!(guard, HostGuard::Disabled).then_some(Self {
            _accepted_on_owner_socket: (),
        })
    }

    /// A stand-in for a request accepted on the owner socket, for unit tests
    /// of owner-only routes. Not compiled outside tests.
    #[cfg(test)]
    pub(crate) fn for_tests() -> Self {
        Self {
            _accepted_on_owner_socket: (),
        }
    }
}

#[cfg(test)]
mod owner_ipc_proof_tests {
    use super::*;

    #[test]
    fn only_the_owner_gated_socket_yields_the_proof() {
        assert!(OwnerIpcConnection::accepted(HostGuard::Disabled).is_some());
        assert!(OwnerIpcConnection::accepted(HostGuard::Loopback { allowed_hosts: &[] }).is_none());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LifecycleControl {
    // Outside tests only the unix TCP transport constructs this; other
    // targets still match on it so the dispatch rules stay shared.
    #[cfg_attr(not(unix), allow(dead_code))]
    Disabled,
    OwnerLocal,
}

/// A dispatch that answers before `crate::api` does, and therefore does not
/// inherit the chat-context gate inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EarlyDispatch {
    LifecycleShutdown,
    LocalControl,
    MainSessionEvents,
}

const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const KEEP_ALIVE_POLL_SLICE: Duration = Duration::from_millis(200);
const MAX_KEEP_ALIVE_REQUESTS: usize = 256;
#[cfg(unix)]
const TCP_KEEP_ALIVE_PRESSURE_THRESHOLD: usize = 48;

#[derive(Clone, Copy)]
struct KeepAliveControl<'a> {
    can_keep_alive: &'a dyn Fn() -> bool,
    set_read_timeout: Option<&'a dyn Fn(Option<Duration>)>,
}

#[derive(Clone, Copy)]
struct HttpStreamPolicy<'a> {
    host_guard: HostGuard<'a>,
    lifecycle: LifecycleControl,
    configure_stream: Option<&'a dyn Fn() -> Result<()>>,
    keep_alive: Option<KeepAliveControl<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HttpStreamOutcome {
    Complete,
    HoldForShutdown,
}

#[cfg(test)]
fn handle_http_stream<R, W>(
    read: R,
    write: W,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    max_body_bytes: Option<usize>,
    guard: HostGuard<'_>,
) -> Result<()>
where
    R: Read,
    W: Write,
{
    handle_http_stream_with_lifecycle(
        read,
        write,
        coven_home,
        status,
        runtime,
        max_body_bytes,
        HttpStreamPolicy {
            host_guard: guard,
            lifecycle: LifecycleControl::Disabled,
            configure_stream: None,
            keep_alive: Some(KeepAliveControl {
                can_keep_alive: &|| true,
                set_read_timeout: None,
            }),
        },
    )
    .map(|_| ())
}

fn handle_http_stream_with_lifecycle<R, W>(
    read: R,
    mut write: W,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    max_body_bytes: Option<usize>,
    policy: HttpStreamPolicy<'_>,
) -> Result<HttpStreamOutcome>
where
    R: Read,
    W: Write,
{
    use crate::threads_clock::request_diagnostics::{self, Phase};
    let HttpStreamPolicy {
        host_guard: guard,
        lifecycle,
        configure_stream,
        keep_alive,
    } = policy;
    let mut reader = BufReader::new(read);
    let mut request_count = 0usize;
    loop {
        let request_line = if request_count == 0 {
            read_http_request_line(&mut reader)?
        } else {
            let Some(line) = read_next_keep_alive_request_line(&mut reader, keep_alive)? else {
                return Ok(HttpStreamOutcome::Complete);
            };
            line
        };
        request_count += 1;
        let is_http_1_1 = request_line_is_http_1_1(&request_line);
        let (method, path) = parse_request_line(&request_line)?;
        let headers = read_http_headers(&mut reader)?;
        let keep_alive_active = is_http_1_1
            && headers.keep_alive_requested
            && !headers.connection_close
            && request_count < MAX_KEEP_ALIVE_REQUESTS
            && keep_alive.is_some_and(|control| (control.can_keep_alive)());
        // On the TCP transport (loopback-only), defend against browser-driven CSRF
        // and DNS-rebinding: a real CLI/proxy client never sends a cross-origin
        // Origin, and a rebinding attack arrives with a non-loopback Host. The Unix
        // socket is filesystem-gated and skips this.
        //
        // `allowed_hosts` (from `--allow-host`) widens the guard by an exact-match
        // allowlist so a trusted reverse proxy — e.g. `tailscale serve`, which
        // forwards a fixed tailnet FQDN it cannot rewrite — can reach the API. The
        // bind stays loopback and the API stays unauthenticated; the operator is
        // asserting an authenticated transport (Tailscale/SSH) fronts that host.
        if let HostGuard::Loopback { allowed_hosts } = guard {
            let host = headers.host.as_deref();
            if !host_is_loopback(host) && !host_in_allowlist(host, allowed_hosts) {
                write_forbidden(
                    &mut write,
                    "Host header must be a loopback or allowed address.",
                )?;
                return Ok(HttpStreamOutcome::Complete);
            }
            if let Some(origin) = headers.origin.as_deref() {
                if !origin_is_loopback(origin) && !origin_in_allowlist(origin, allowed_hosts) {
                    write_forbidden(&mut write, "Cross-origin requests are not allowed.")?;
                    return Ok(HttpStreamOutcome::Complete);
                }
            }
        }
        if crate::session_policy::is_restricted_route(method, path) {
            let authority = match guard {
                HostGuard::Disabled => crate::api::RequestAuthority::OwnerLocalIpc,
                HostGuard::Loopback { .. } => crate::api::RequestAuthority::Tcp,
            };
            let response = if let Some(response) =
                crate::session_policy::preflight(authority, headers.content_length)?
            {
                response
            } else {
                match read_http_body(&mut reader, headers.content_length) {
                    Ok(body) => crate::session_policy::restricted_response(
                        body.as_deref().map(str::as_bytes),
                        authority,
                        UtcTime::now().timestamp_millis(),
                    )?,
                    Err(error) if error.downcast_ref::<std::string::FromUtf8Error>().is_some() => {
                        crate::session_policy::invalid_request(
                            "Restricted session request must be valid UTF-8 JSON.",
                        )?
                    }
                    Err(error) => return Err(error),
                }
            };
            write_api_response(&mut write, &response)?;
            return Ok(HttpStreamOutcome::Complete);
        }
        if crate::dispatch::is_route(method, path) {
            // Refuse a dispatch the transport cannot carry before reading its
            // body, as for a restricted session.
            let authority = match guard {
                HostGuard::Disabled => crate::api::RequestAuthority::OwnerLocalIpc,
                HostGuard::Loopback { .. } => crate::api::RequestAuthority::Tcp,
            };
            if let Some(response) = crate::dispatch::preflight(authority, headers.content_length)? {
                write_api_response(&mut write, &response)?;
                return Ok(HttpStreamOutcome::Complete);
            }
        }
        if let Some(max) = max_body_bytes {
            if headers.content_length > max {
                write_payload_too_large(&mut write, max)?;
                return Ok(HttpStreamOutcome::Complete);
            }
        }
        const MAX_LIFECYCLE_REQUEST_BODY_BYTES: usize = 16 * 1024;
        if lifecycle == LifecycleControl::OwnerLocal
            && method == "POST"
            && path == "/api/v1/internal/lifecycle/shutdown"
            && headers.content_length > MAX_LIFECYCLE_REQUEST_BODY_BYTES
        {
            write_payload_too_large(&mut write, MAX_LIFECYCLE_REQUEST_BODY_BYTES)?;
            return Ok(HttpStreamOutcome::Complete);
        }
        let _request_trace = request_diagnostics::begin(coven_home, method, path);
        let body = read_http_body(&mut reader, headers.content_length)?;
        request_diagnostics::checkpoint(Phase::BodyRead);
        let authority = match guard {
            HostGuard::Disabled => crate::api::RequestAuthority::OwnerLocalIpc,
            HostGuard::Loopback { .. } => crate::api::RequestAuthority::Tcp,
        };
        // Which pre-API dispatch, if any, owns this request.
        //
        // Deciding this once is what keeps the chat-context gate honest. The gate
        // runs exactly when a request would answer without reaching
        // `api::handle_request_with_runtime_and_authority` -- which applies the
        // same gate itself -- and every bypassing request is dispatched from this
        // same decision, so the two cannot drift apart the way a path-prefix test
        // would. Requests that do reach the handler are gated there, and are not
        // re-parsed here.
        let early_dispatch = if lifecycle == LifecycleControl::OwnerLocal
            && method == "POST"
            && path == "/api/v1/internal/lifecycle/shutdown"
        {
            Some(EarlyDispatch::LifecycleShutdown)
        } else if matches!(guard, HostGuard::Disabled)
            && crate::mobile_memory::gateway::claims_local_control(path)
        {
            Some(EarlyDispatch::LocalControl)
        } else if crate::main_session_events::claims(method, path) {
            Some(EarlyDispatch::MainSessionEvents)
        } else {
            None
        };
        // Classify the path exactly as the API handler does, so a route it would
        // have admitted is not refused here as some other route. An unsupported or
        // malformed version prefix cannot reach an early dispatch, and the handler
        // owns its 404.
        let intent_rejection = match early_dispatch {
            Some(_) => match crate::api_routes::normalize_api_route(
                crate::api_routes::split_path_query(path).0,
            ) {
                crate::api_routes::ApiRoute::Route(route) => {
                    crate::chat_context_admission::reject_api_intent(
                        method,
                        route.as_ref(),
                        body.as_deref(),
                        authority,
                    )?
                }
                crate::api_routes::ApiRoute::Unsupported(_)
                | crate::api_routes::ApiRoute::Malformed => None,
            },
            None => None,
        };
        let etag_key = if early_dispatch.is_none() && intent_rejection.is_none() {
            etag_cache::sessions_etag_cache_key(coven_home, method, path)
        } else {
            None
        };
        let rev_before = etag_key
            .as_ref()
            .and_then(|_| etag_cache::capture_store_revision(coven_home));
        if let (Some(if_none_match), Some(key), Some(rev)) = (
            headers.if_none_match.as_deref(),
            etag_key.as_ref(),
            rev_before.as_ref(),
        ) {
            if let Some(cached_etag) = etag_cache::lookup_cached_etag(key, rev) {
                if if_none_match_names(if_none_match, &cached_etag) {
                    request_diagnostics::checkpoint(Phase::HandlerReturned);
                    request_diagnostics::checkpoint(Phase::ResponseBegin);
                    write_not_modified_response(&mut write, &cached_etag, keep_alive_active)?;
                    request_diagnostics::checkpoint(Phase::ResponseReady);
                    if keep_alive_active {
                        let _ = write.flush();
                        continue;
                    }
                    return Ok(HttpStreamOutcome::Complete);
                }
            }
        }
        let (response, hold_for_shutdown) = if let Some(rejection) = intent_rejection {
            (rejection, false)
        } else if matches!(early_dispatch, Some(EarlyDispatch::MainSessionEvents)) {
            let response = crate::main_session_events::handle(
                coven_home,
                crate::api_routes::split_path_query(path).1,
                headers.last_event_id.as_deref(),
                &mut write,
                configure_stream,
            )?;
            if let Some(response) = response {
                write_api_response(&mut write, &response)?;
            }
            return Ok(HttpStreamOutcome::Complete);
        } else if matches!(early_dispatch, Some(EarlyDispatch::LifecycleShutdown)) {
            lifecycle_shutdown_response(status.as_ref(), body.as_deref())?
        } else {
            let local_control = match early_dispatch {
                Some(EarlyDispatch::LocalControl) => {
                    crate::mobile_memory::gateway::handle_local_control(
                        method,
                        path,
                        body.as_deref(),
                    )
                }
                _ => None,
            };
            let owner_ipc = OwnerIpcConnection::accepted(guard);
            let response = match local_control.unwrap_or_else(|| {
                crate::api::handle_daemon_request(
                    method,
                    path,
                    coven_home,
                    status.clone(),
                    body.as_deref(),
                    runtime,
                    authority,
                    owner_ipc.as_ref(),
                )
            }) {
                Ok(response) => response,
                Err(error) => {
                    append_daemon_recovery_log(
                        coven_home,
                        &format!("API handler error for {method} {path}: {error:#}"),
                    );
                    write_internal_server_error(&mut write, &format!("{error:#}"))?;
                    return Ok(HttpStreamOutcome::Complete);
                }
            };
            (response, false)
        };
        let keep_alive_response = keep_alive_active && !hold_for_shutdown && response.status < 500;
        let advertise_keep_alive =
            keep_alive.is_some() && method == "GET" && matches!(path, "/api/v1/health" | "/health");
        request_diagnostics::checkpoint(Phase::HandlerReturned);
        request_diagnostics::checkpoint(Phase::ResponseBegin);
        let computed_etag = write_api_response_conditional_with_options(
            &mut write,
            &response,
            method,
            headers.if_none_match.as_deref(),
            keep_alive_response,
            advertise_keep_alive,
        )?;
        if let (Some(key), Some(before), Some(etag)) = (etag_key, rev_before, computed_etag) {
            if etag_cache::capture_store_revision(coven_home).as_ref() == Some(&before) {
                etag_cache::store_cached_etag(key, before, etag);
            }
        }
        request_diagnostics::checkpoint(Phase::ResponseReady);
        if hold_for_shutdown {
            return Ok(HttpStreamOutcome::HoldForShutdown);
        }
        if keep_alive_response {
            let _ = write.flush();
            continue;
        }
        return Ok(HttpStreamOutcome::Complete);
    }
}

/// Strong content tag for a JSON body: a truncated BLAKE3 hash, quoted.
fn json_body_etag(body: &str) -> String {
    let hash = blake3::hash(body.as_bytes()).to_hex();
    format!("\"{}\"", &hash.as_str()[..32])
}

/// Whether an `If-None-Match` header names `etag` (a list, a weak prefix, or `*`).
fn if_none_match_names(header: &str, etag: &str) -> bool {
    let bare = etag.trim_start_matches("W/");
    header
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == bare)
}

fn connection_headers(keep_alive: bool) -> &'static str {
    if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=15, max=256"
    } else {
        "Connection: close"
    }
}

fn write_not_modified_response<W: Write>(
    write: &mut W,
    etag: &str,
    keep_alive: bool,
) -> Result<()> {
    // No Content-Length on a 304: there it would describe the selected
    // representation (RFC 9110 §8.6).
    let conn = connection_headers(keep_alive);
    let http = format!("HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\n{conn}\r\n\r\n");
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(())
}

/// Conditional GET (#1153). A successful JSON `GET` carries a content `ETag`,
/// and a request whose `If-None-Match` already names it gets a bodiless `304`.
/// Pollers such as Coven Cave's chat list then skip re-downloading and
/// re-parsing an unchanged payload (the session list is ~1.4 MB on a real
/// profile). Every other response is written exactly as before.
#[cfg(test)]
fn write_api_response_conditional<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    method: &str,
    if_none_match: Option<&str>,
) -> Result<()> {
    write_api_response_conditional_with_options(
        write,
        response,
        method,
        if_none_match,
        false,
        false,
    )
    .map(|_| ())
}

fn write_api_response_conditional_with_options<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    method: &str,
    if_none_match: Option<&str>,
    keep_alive: bool,
    advertise_keep_alive: bool,
) -> Result<Option<String>> {
    if method != "GET"
        || response.status != 200
        || !response.content_type.starts_with("application/json")
    {
        write_api_response_with_keep_alive(write, response, keep_alive)?;
        return Ok(None);
    }
    let etag = json_body_etag(&response.body);
    if if_none_match.is_some_and(|header| if_none_match_names(header, &etag)) {
        write_not_modified_response(write, &etag, keep_alive)?;
        return Ok(Some(etag));
    }
    let conn = connection_headers(keep_alive);
    let advertise = if advertise_keep_alive {
        "X-Coven-Keep-Alive: 1\r\n"
    } else {
        ""
    };
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nETag: {etag}\r\n{advertise}{conn}\r\n\r\n{}",
        response.content_type,
        response.body.len(),
        response.body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(Some(etag))
}

fn write_api_response<W: Write>(write: &mut W, response: &crate::api::ApiResponse) -> Result<()> {
    write_api_response_with_keep_alive(write, response, false)
}

fn write_api_response_with_keep_alive<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    keep_alive: bool,
) -> Result<()> {
    let reason = http_reason_phrase(response.status);
    let conn = connection_headers(keep_alive);
    let http = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{conn}\r\n\r\n{}",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
        response.body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LifecycleShutdownRequest {
    api_version: String,
    daemon: DaemonStatus,
}

fn lifecycle_shutdown_response(
    status: Option<&DaemonStatus>,
    body: Option<&str>,
) -> Result<(crate::api::ApiResponse, bool)> {
    let request = match body
        .filter(|body| !body.trim().is_empty())
        .map(serde_json::from_str::<LifecycleShutdownRequest>)
    {
        Some(Ok(request)) => request,
        Some(Err(error)) => {
            return Ok((
                crate::api::api_error(
                    400,
                    "invalid_request",
                    &format!("invalid daemon shutdown request: {error}"),
                    None,
                )?,
                false,
            ))
        }
        None => {
            return Ok((
                crate::api::api_error(
                    400,
                    "invalid_request",
                    "daemon shutdown request body is required",
                    None,
                )?,
                false,
            ))
        }
    };
    let Some(status) = status else {
        return Ok((
            crate::api::api_error(
                409,
                "daemon_identity_mismatch",
                "Daemon identity is unavailable; refusing lifecycle shutdown.",
                None,
            )?,
            false,
        ));
    };
    if request.api_version != crate::api::COVEN_API_NAMED_VERSION || request.daemon != *status {
        return Ok((
            crate::api::api_error(
                409,
                "daemon_identity_mismatch",
                "Daemon identity did not match; refusing lifecycle shutdown.",
                None,
            )?,
            false,
        ));
    }
    Ok((
        crate::api::json_response(
            202,
            &serde_json::json!({
                "ok": true,
                "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                "capabilities": if cfg!(windows) { serde_json::json!({ "structuredErrors": true, "lifecycleShutdown": "observed-workers-v1" }) } else { serde_json::json!({ "structuredErrors": true }) },
                "daemon": status,
            }),
        )?,
        true,
    ))
}

fn write_internal_server_error<W: Write>(write: &mut W, message: &str) -> Result<()> {
    let body = serde_json::json!({
        "ok": false,
        "error": {
            "code": "internal_error",
            "message": message,
        },
    })
    .to_string();
    let http = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 500 response")?;
    Ok(())
}

fn write_payload_too_large<W: Write>(write: &mut W, max: usize) -> Result<()> {
    let body = format!(
        "{{\"ok\":false,\"error\":{{\"code\":\"payload_too_large\",\"message\":\"Request body exceeds {max}-byte limit.\"}}}}",
    );
    let http = format!(
        "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 413 response")?;
    Ok(())
}

fn host_is_loopback(host: Option<&str>) -> bool {
    match host {
        Some(h) => is_loopback_host(strip_port(h.trim())),
        None => false,
    }
}

fn origin_is_loopback(origin: &str) -> bool {
    match origin.trim().split_once("://") {
        Some((_scheme, rest)) => is_loopback_host(strip_port(rest)),
        None => false,
    }
}

/// Exact (case-insensitive, port-insensitive) match of a request `Host` against
/// the `--allow-host` allowlist. Hostnames are case-insensitive; ports are
/// stripped on both sides. No wildcards — a rebinding attacker must control the
/// exact host the operator vouched for, which they cannot forge over the
/// authenticated transport that fronts it.
fn host_in_allowlist(host: Option<&str>, allowed: &[String]) -> bool {
    match host {
        Some(h) => {
            let h = strip_port(h.trim());
            allowed
                .iter()
                .any(|a| strip_port(a.trim()).eq_ignore_ascii_case(h))
        }
        None => false,
    }
}

/// Exact origin check applied to a request `Origin` (`scheme://host[:port]`).
///
/// Browser origins include the scheme and port, so do not reuse the Host guard's
/// port-insensitive hostname comparison here. `--allow-host example.com` trusts
/// only the HTTPS origin for that exact authority (`https://example.com`), while
/// `--allow-host example.com:8443` trusts `https://example.com:8443`.
fn origin_in_allowlist(origin: &str, allowed: &[String]) -> bool {
    let Some(normalized_origin) = normalize_https_origin(origin) else {
        return false;
    };
    allowed.iter().any(|allowed_host| {
        normalize_allowed_origin(allowed_host)
            .as_deref()
            .is_some_and(|allowed_origin| allowed_origin.eq_ignore_ascii_case(&normalized_origin))
    })
}

/// An `--allow-host` entry is a bare authority (`host` or `host:port`). Any
/// slash means a scheme or a path was supplied, and the entry never matches:
/// stripping a trailing slash first would let `example.com/` or `https:///`
/// collapse into an authority the documented contract says is rejected.
fn normalize_allowed_origin(allowed_host: &str) -> Option<String> {
    let authority = allowed_host.trim();
    if authority.is_empty() || authority.contains('/') {
        return None;
    }
    Some(format!("https://{authority}"))
}

/// A serialized `Origin` header is `scheme://authority` with no trailing slash
/// and no path, so anything else is rejected rather than repaired.
fn normalize_https_origin(origin: &str) -> Option<String> {
    let (scheme, authority) = origin.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") || authority.is_empty() || authority.contains('/') {
        return None;
    }
    Some(format!("https://{authority}"))
}

fn strip_port(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal like [::1]:8080 -> ::1
        return rest.split(']').next().unwrap_or(rest);
    }
    authority.split(':').next().unwrap_or(authority)
}

fn is_loopback_host(host: &str) -> bool {
    // Parse as an IP and ask the address itself — never a string prefix. A prefix
    // test like `starts_with("127.")` would also accept attacker hostnames such as
    // `127.evil.com`, defeating the DNS-rebinding guard this function backs.
    if host == "localhost" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

fn write_forbidden<W: Write>(write: &mut W, reason: &str) -> Result<()> {
    let body =
        format!("{{\"ok\":false,\"error\":{{\"code\":\"forbidden\",\"message\":\"{reason}\"}}}}");
    let http = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 403 response")?;
    Ok(())
}

// Accept + serve in one call. Production no longer uses this (the accept loop
// threads each connection via serve_accepted_connection); it remains for tests
// that drive a listener end-to-end, hence cfg(test).
#[cfg(all(unix, test))]
pub fn serve_next_connection(
    listener: &UnixListener,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
) -> Result<()> {
    let (stream, _) = listener
        .accept()
        .context("failed to accept API connection")?;
    serve_accepted_connection(stream, coven_home, status, runtime).map(|_| ())
}

/// Serve a single already-accepted Unix connection. Split out of
/// `serve_next_connection` so the accept loop can hand each connection to its
/// own thread (see `serve_forever`) — accept stays serial and cheap, while the
/// blocking request handling runs off the accept thread.
#[cfg(all(unix, test))]
fn serve_accepted_connection(
    stream: UnixStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
) -> Result<Option<UnixStream>> {
    serve_accepted_connection_with_keep_alive(stream, coven_home, status, runtime, &|| {
        !daemon_termination_requested()
    })
}

#[cfg(unix)]
fn serve_accepted_connection_with_keep_alive(
    stream: UnixStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    can_keep_alive: &dyn Fn() -> bool,
) -> Result<Option<UnixStream>> {
    stream
        .set_nonblocking(false)
        .context("failed to configure accepted Unix API connection")?;
    // Best-effort I/O timeouts so a stalled client doesn't pin the handler
    // thread forever. These are an optimization, not a precondition: on macOS
    // setsockopt(SO_RCVTIMEO) returns EINVAL (os error 22) for some accepted
    // fds (e.g. a peer already half-closed by accept time), and a connection
    // that merely could not have a timeout applied is still serviceable. Making
    // this fatal aborted those connections and flooded the recovery log with
    // "failed to set read timeout" — to a polling client like CovenCave it looked
    // like the daemon constantly dropping. Mirror the named-pipe path, which
    // already sets these best-effort, and serve the request regardless.
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
    let read = stream.try_clone().context("failed to clone Unix stream")?;
    // Apply a body cap even on local Unix sockets: a buggy or hostile local
    // process should not be able to OOM the daemon with a huge payload.
    let configure_stream = || {
        stream
            .set_write_timeout(Some(crate::main_session_events::WRITE_TIMEOUT))
            .context("failed to bound SSE writes")
    };
    let set_read_timeout = |timeout: Option<Duration>| {
        let _ = stream.set_read_timeout(Some(timeout.unwrap_or(SOCKET_IO_TIMEOUT)));
    };
    let outcome = handle_http_stream_with_lifecycle(
        read,
        &stream,
        coven_home,
        status,
        runtime,
        Some(MAX_SOCKET_BODY_BYTES),
        HttpStreamPolicy {
            host_guard: HostGuard::Disabled,
            lifecycle: LifecycleControl::OwnerLocal,
            configure_stream: Some(&configure_stream),
            keep_alive: Some(KeepAliveControl {
                can_keep_alive,
                set_read_timeout: Some(&set_read_timeout),
            }),
        },
    )?;
    Ok((outcome == HttpStreamOutcome::HoldForShutdown).then_some(stream))
}

fn http_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "OK",
    }
}

fn read_http_request_line<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .context("failed to read API request line")?;
    if line.is_empty() {
        anyhow::bail!("empty API request");
    }
    Ok(line)
}

fn read_next_keep_alive_request_line<R: BufRead>(
    reader: &mut R,
    keep_alive: Option<KeepAliveControl<'_>>,
) -> Result<Option<String>> {
    let Some(control) = keep_alive else {
        return Ok(None);
    };
    let idle_deadline = Instant::now() + KEEP_ALIVE_IDLE_TIMEOUT;
    if let Some(set_timeout) = control.set_read_timeout {
        set_timeout(Some(KEEP_ALIVE_POLL_SLICE));
    }
    let mut line = String::new();
    let result = loop {
        if daemon_termination_requested() {
            break Ok(None);
        }
        match reader.read_line(&mut line) {
            Ok(0) => {
                if line.is_empty() {
                    break Ok(None);
                }
                break Err(anyhow::anyhow!(
                    "truncated API request line on keep-alive connection"
                ));
            }
            Ok(_) => break Ok(Some(line)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                // Only shed a keep-alive socket under slot pressure once it has
                // actually gone idle for a poll slice, never immediately after
                // promising `Connection: keep-alive` to a pipelined/active peer.
                if !line.is_empty()
                    || Instant::now() >= idle_deadline
                    || !(control.can_keep_alive)()
                {
                    break Ok(None);
                }
            }
            Err(error) => break Err(error).context("failed to read API request line"),
        }
    };
    if let Some(set_timeout) = control.set_read_timeout {
        set_timeout(None);
    }
    result
}

struct ParsedHeaders {
    content_length: usize,
    host: Option<String>,
    origin: Option<String>,
    if_none_match: Option<String>,
    last_event_id: Option<String>,
    keep_alive_requested: bool,
    connection_close: bool,
}

fn read_http_headers<R: BufRead>(reader: &mut R) -> Result<ParsedHeaders> {
    let mut headers = ParsedHeaders {
        content_length: 0,
        host: None,
        origin: None,
        if_none_match: None,
        last_event_id: None,
        keep_alive_requested: false,
        connection_close: false,
    };
    let mut header = String::new();
    loop {
        header.clear();
        let bytes = reader
            .read_line(&mut header)
            .context("failed to read API request header")?;
        if bytes == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                headers.content_length = value.parse().context("invalid Content-Length header")?;
            } else if name.eq_ignore_ascii_case("host") {
                headers.host = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("origin") {
                headers.origin = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("connection") {
                for token in value.split(',').map(str::trim) {
                    if token.eq_ignore_ascii_case("keep-alive") {
                        headers.keep_alive_requested = true;
                    } else if token.eq_ignore_ascii_case("close") {
                        headers.connection_close = true;
                    }
                }
            } else if name.eq_ignore_ascii_case("last-event-id") {
                // Repeated cursors are ambiguous; retain a bounded invalid
                // sentinel so the SSE route returns a structured 400.
                headers.last_event_id =
                    Some(if headers.last_event_id.is_some() || value.len() > 19 {
                        "invalid".to_owned()
                    } else {
                        value.to_owned()
                    });
            } else if name.eq_ignore_ascii_case("if-none-match") {
                // Repeated field lines form one comma-separated list (RFC 9110 §5.3).
                headers.if_none_match = Some(match headers.if_none_match.take() {
                    Some(previous) => format!("{previous}, {value}"),
                    None => value.to_string(),
                });
            }
        }
    }
    Ok(headers)
}

fn request_line_is_http_1_1(line: &str) -> bool {
    line.split_whitespace().nth(2) == Some("HTTP/1.1")
}

fn read_http_body<R: Read>(reader: &mut R, content_length: usize) -> Result<Option<String>> {
    if content_length == 0 {
        return Ok(None);
    }
    let mut bytes = vec![0; content_length];
    reader
        .read_exact(&mut bytes)
        .context("failed to read API request body")?;
    String::from_utf8(bytes)
        .map(Some)
        .context("API request body was not valid UTF-8")
}

fn parse_request_line(line: &str) -> Result<(&str, &str)> {
    let mut parts = line.split_whitespace();
    let method = parts.next().context("missing HTTP method")?;
    let path = parts.next().context("missing HTTP path")?;
    Ok((method, path))
}

#[cfg(any(windows, test))]
fn owner_only_pipe_sddl(owner_sid: &str) -> String {
    format!("O:{owner_sid}D:(A;;GA;;;OW)")
}

#[cfg(windows)]
fn owner_only_pipe_security_descriptor(
) -> Result<interprocess::os::windows::security_descriptor::SecurityDescriptor> {
    use interprocess::os::windows::security_descriptor::SecurityDescriptor;
    use widestring::U16CString;

    let owner = current_windows_user_sid()?;
    let owner = owner.to_sddl_string()?;
    // Explicitly bind the descriptor owner to TokenUser, rather than allowing
    // Windows to derive it from a configurable TokenOwner. The DACL continues
    // to grant Generic All solely through the OWNER RIGHTS SID.
    let sddl = U16CString::from_str(owner_only_pipe_sddl(&owner))
        .context("failed to encode owner-only named pipe security descriptor")?;
    SecurityDescriptor::deserialize(&sddl)
        .context("failed to build owner-only named pipe security descriptor")
}

#[cfg(windows)]
pub(crate) fn windows_pipe_name(coven_home: &Path) -> Result<String> {
    daemon_windows_pipe_name(coven_home)
}

/// Fully qualified Windows named-pipe endpoint for this Coven profile.
///
/// `windows_pipe_name` remains the name passed to `interprocess`, while
/// diagnostics need the concrete endpoint users can compare against a profile
/// root without treating the IPC surface as absent.
#[cfg(windows)]
pub(crate) fn windows_pipe_path(coven_home: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(r"\\.\pipe").join(daemon_windows_pipe_name(coven_home)?))
}

/// Put the Windows daemon itself in a process-lifetime kill-on-close Job.
///
/// Children inherit every non-breakaway parent Job at CreateProcess time.
/// This supplies birth-time containment for the narrow interval before a
/// suspended noninteractive child is assigned to its per-session Job. The
/// handle is intentionally retained by the process until kernel teardown; an
/// abrupt daemon process termination then closes it and kills every inherited
/// descendant, while the per-session Job remains the checked,
/// explicit cancellation owner during normal operation.
///
/// This Job is a required startup invariant, not an optional backstop. The
/// per-session Job becomes the normal owner only after attachment, so running
/// without the daemon Job would reopen a birth-to-attachment interval where an
/// abrupt daemon exit could orphan the suspended child. Creation,
/// configuration, or assignment failure therefore aborts daemon startup
/// instead of continuing with degraded containment.
#[cfg(windows)]
fn install_daemon_lifetime_job() -> Result<()> {
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

    install_daemon_lifetime_job_with(|job, process| {
        // SAFETY: both handles are supplied by the checked installer below.
        if unsafe { AssignProcessToJobObject(job, process) } == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    })
}

#[cfg(windows)]
fn install_daemon_lifetime_job_with(
    assign_process: impl FnOnce(
        windows_sys::Win32::Foundation::HANDLE,
        windows_sys::Win32::Foundation::HANDLE,
    ) -> std::io::Result<()>,
) -> Result<()> {
    use std::mem::size_of;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{
            JobObjects::{
                CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            },
            Threading::GetCurrentProcess,
        },
    };

    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        anyhow::ensure!(
            job != INVALID_HANDLE_VALUE && !job.is_null(),
            "failed to create daemon lifetime Job: {}",
            std::io::Error::last_os_error()
        );
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const std::ffi::c_void,
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        ) == 0
        {
            let error = std::io::Error::last_os_error();
            CloseHandle(job);
            return Err(error).context("failed to configure daemon lifetime Job");
        }
        if let Err(error) = assign_process(job, GetCurrentProcess()) {
            CloseHandle(job);
            return Err(error).context(
                "failed to assign Coven daemon to its lifetime Job; the parent Job must permit modern nested jobs",
            );
        }
        // HANDLE is Copy and has no Rust destructor. Deliberately do not call
        // CloseHandle: kernel process teardown is the lifetime boundary this
        // Job is designed to enforce.
    }
    Ok(())
}

#[cfg(windows)]
pub fn serve_forever(
    coven_home: &Path,
    started_at: String,
    tcp_addr: Option<&str>,
    allowed_hosts: &[String],
) -> Result<()> {
    serve_forever_with_lifetime_job_installer(
        coven_home,
        started_at,
        tcp_addr,
        allowed_hosts,
        install_daemon_lifetime_job,
    )
}

#[cfg(windows)]
fn serve_forever_with_lifetime_job_installer(
    coven_home: &Path,
    started_at: String,
    tcp_addr: Option<&str>,
    allowed_hosts: &[String],
    install_lifetime_job: impl FnOnce() -> Result<()>,
) -> Result<()> {
    use interprocess::{
        local_socket::{prelude::*, GenericNamespaced, ListenerNonblockingMode, ListenerOptions},
        os::windows::local_socket::ListenerOptionsExt,
    };

    let _ = tcp_addr; // TCP not wired on Windows in this prototype
    let _ = allowed_hosts; // only meaningful on the (Unix) TCP transport

    let _serve_lock = acquire_serve_lock(coven_home)?;
    // Synthetic fixture builds only: observe store syncs before the first open.
    #[cfg(feature = "threads-test-clock")]
    crate::ward_power_loss_fixture::activate_for_daemon(coven_home)?;
    install_lifetime_job()?;
    DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
    let pipe_name = windows_pipe_name(coven_home)?;
    let status = DaemonStatus {
        pid: std::process::id(),
        started_at: started_at.clone(),
        socket: pipe_name.clone(),
        process_creation_time: Some(WindowsProcessCreationTime::new(
            coven_client::windows_process_creation_time(std::process::id())
                .map_err(anyhow::Error::new)?
                .context("current Windows daemon process was not live during startup")?,
        )?),
    };
    let name = pipe_name
        .to_ns_name::<GenericNamespaced>()
        .context("failed to create named pipe name")?;
    let security_descriptor = owner_only_pipe_security_descriptor()?;
    let listener = ListenerOptions::new()
        .name(name)
        .security_descriptor(security_descriptor)
        .create_sync()
        .context("failed to bind Windows named pipe")?;
    listener
        .set_nonblocking(ListenerNonblockingMode::Accept)
        .context("failed to make Windows daemon accept interruptible")?;
    // Claim the pipe before mutating shared daemon/session state. A duplicate
    // daemon must fail at bind without replacing the incumbent's daemon.json
    // or marking sessions owned by that live daemon orphaned.
    let mut startup_store = initialize_daemon_store(coven_home)
        .inspect_err(|error| startup_failure::record_store_failure(coven_home, &status, error))?;
    write_startup_status(coven_home, &status)?;
    // Match the Unix runtime interval; status publication is not readiness.
    let mut startup = StartupCheckpointObserver::new(Instant::now());
    startup.append(coven_home, StartupCheckpoint::RuntimeInitializeBegin);
    recover_orphaned_sessions(coven_home, &started_at)?;
    startup.append(coven_home, StartupCheckpoint::OrphanedSessionsEnd);
    recover_stale_created_sessions(coven_home, &started_at)?;
    startup.append(coven_home, StartupCheckpoint::StaleCreatedSessionsEnd);
    recover_orphaned_afs_mounts(coven_home);
    startup.append(coven_home, StartupCheckpoint::AfsRecoveryEnd);
    let _ = crate::coven_calls::reconcile_copy_at_start(coven_home);

    let runtime = Arc::new(LiveSessionRuntime::try_with_coven_home(
        coven_home.to_path_buf(),
    )?);
    startup.append(coven_home, StartupCheckpoint::SessionRuntimeEnd);
    start_threads_proposal_scheduler(coven_home)?;
    startup.append(coven_home, StartupCheckpoint::ThreadsSchedulerEnd);
    start_store_maintenance_scheduler(coven_home)?;
    startup.append(coven_home, StartupCheckpoint::MaintenanceSchedulerEnd);
    start_session_liveness_sweeper(coven_home, &runtime)?;
    startup.append(coven_home, StartupCheckpoint::LivenessSweeperEnd);
    let automations_scheduler =
        crate::automations::daemon_tick::start_automations_scheduler(coven_home, runtime.clone())?;
    startup.append(coven_home, StartupCheckpoint::AutomationsSchedulerEnd);
    let retained_mobile_owner = crate::mobile_memory::gateway::process::RetainedOwnerGuard;
    let mut mobile_gateway = crate::mobile_memory::gateway::start_mobile_gateway_for_daemon(
        coven_home,
    )
    .inspect_err(|error| {
        startup_store.close_before_reporting_failure();
        startup_failure::record(coven_home, &status, error);
    })?;
    startup.append(coven_home, StartupCheckpoint::MobileGatewayEnd);

    let slots = Arc::new(slots::Slots::default());
    let windows_workers = worker_pool::WorkerPool::new(
        "coven-windows-api",
        worker_pool::DEFAULT_MAX_WORKERS,
        worker_pool::DEFAULT_IDLE_TIMEOUT,
    );
    startup.append(coven_home, StartupCheckpoint::ApiAcceptLoopEnter);
    startup_store.close_after_readiness();
    let shutdown_connections =
        Arc::new(Mutex::new(Vec::<interprocess::local_socket::Stream>::new()));
    loop {
        if daemon_termination_requested() {
            break;
        }
        let stream = match listener.accept() {
            Ok(s) => s,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                slots.drained();
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(error) => {
                eprintln!("coven daemon: pipe accept error: {error:#}");
                continue;
            }
        };
        if daemon_termination_requested() {
            drop(stream);
            break;
        }
        let conn_home = coven_home.to_path_buf();
        let conn_status = status.clone();
        let conn_runtime = Arc::clone(&runtime);
        let Some(permit) = slots.acquire() else {
            drop(stream);
            continue;
        };
        if daemon_termination_requested() {
            break;
        }
        let conn_shutdown_connections = Arc::clone(&shutdown_connections);
        let spawn_result = windows_workers.execute(move || {
            match serve_named_pipe_connection(
                &stream,
                &conn_home,
                Some(conn_status),
                conn_runtime.as_ref(),
            ) {
                Ok(HttpStreamOutcome::HoldForShutdown) => {
                    permit.charge_shutdown();
                    retain_windows_shutdown_connection(&conn_shutdown_connections, stream);
                }
                Ok(HttpStreamOutcome::Complete) => {}
                Err(error) => {
                    if !is_client_disconnect(&error) {
                        eprintln!("coven daemon: pipe connection error: {error:#}");
                    }
                }
            }
        });
        if let Err(error) = spawn_result {
            eprintln!("coven daemon: failed to spawn pipe handler: {error:#}");
        }
    }
    // The exact same absolute stop budget includes scheduler/session work
    // before the native authority boundary is asked to stop.
    let shutdown_deadline = Instant::now() + slots.cleanup_budget();
    if let Some(worker) = mobile_gateway.as_ref() {
        worker.request_shutdown();
    }
    let scheduler_deadline = Instant::now() + Duration::from_millis(250);
    automations_scheduler.request_shutdown();
    let runtime_shutdown = runtime
        .shutdown_all_until(shutdown_deadline)
        .context("failed to terminate live sessions during Windows daemon shutdown");
    let scheduler_shutdown = automations_scheduler.finish_shutdown(scheduler_deadline);
    let mobile_shutdown = mobile_gateway
        .as_mut()
        .map(|worker| worker.shutdown_until(shutdown_deadline))
        .unwrap_or(Ok(()));
    drop(mobile_gateway);
    // On failure, this blocks while retaining the profile lease (owned by
    // main), serving lock, pipe listener and daemon status. CLI timeout must
    // not escalate termination of a peer advertising this contract.
    drop(retained_mobile_owner);
    drop(listener);
    shutdown_connections
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
    scheduler_shutdown
        .and(runtime_shutdown)
        .and(mobile_shutdown)
}

#[cfg(windows)]
fn retain_windows_shutdown_connection(
    connections: &Mutex<Vec<interprocess::local_socket::Stream>>,
    stream: interprocess::local_socket::Stream,
) {
    connections
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .push(stream);
    // Only a validated identity request whose acknowledgement was written and
    // whose exact pipe is now retained may start cooperative shutdown.
    DAEMON_TERMINATION_REQUESTED.store(true, Ordering::Release);
}

#[cfg(all(test, windows))]
#[path = "daemon_windows_retained_tests.rs"]
mod windows_retained_tests;

#[cfg(windows)]
fn serve_named_pipe_connection(
    stream: &interprocess::local_socket::Stream,
    home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
) -> Result<HttpStreamOutcome> {
    use interprocess::local_socket::traits::Stream as _;
    let _ = stream.set_recv_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_send_timeout(Some(SOCKET_IO_TIMEOUT));
    let streaming = std::cell::Cell::new(false);
    let configure = || {
        // Windows named pipes do not support I/O timeouts. Nonblocking writes
        // let the SSE frame deadline own slow-reader disconnection instead.
        stream
            .set_nonblocking(true)
            .context("failed to bound SSE pipe writes")?;
        streaming.set(true);
        Ok(())
    };
    let result = handle_http_stream_with_lifecycle(
        stream,
        stream,
        home,
        status,
        runtime,
        Some(MAX_SOCKET_BODY_BYTES),
        HttpStreamPolicy {
            host_guard: HostGuard::Disabled,
            lifecycle: LifecycleControl::OwnerLocal,
            configure_stream: Some(&configure),
            keep_alive: None,
        },
    );
    if streaming.get()
        || result
            .as_ref()
            .is_ok_and(|outcome| *outcome == HttpStreamOutcome::HoldForShutdown)
    {
        // A stalled SSE reader must not migrate to interprocess's background
        // flush/limbo pool when the connection is dropped.
        let interprocess::local_socket::Stream::NamedPipe(pipe) = stream;
        pipe.inner().assume_flushed();
    }
    result
}

#[cfg(test)]
#[path = "runtime_shutdown_deadline_tests.rs"]
mod runtime_shutdown_deadline_tests;

#[cfg(all(test, unix))]
#[path = "daemon_startup_stop_tests.rs"]
mod startup_mobile_stop_tests;

#[cfg(all(test, unix))]
#[path = "daemon_panic_retained_tests.rs"]
mod panic_retained_tests;

#[cfg(test)]
mod tests;
