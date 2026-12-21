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

mod http;
mod lifecycle;
mod recovery;
mod runtime;
#[cfg(all(test, unix))]
#[path = "daemon_scoped_launch_tests.rs"]
mod scoped_launch_tests;
mod slots;
mod startup_failure;
#[cfg(any(windows, test))]
mod windows;
#[cfg(any(windows, test))]
mod windows_pty_stop;
#[cfg(all(unix, test))]
pub use http::serve_next_connection;
use http::*;
#[cfg(any(unix, test))]
pub use lifecycle::daemon_socket_path;
#[cfg(unix)]
pub(crate) use lifecycle::finish_daemon_request;
#[cfg(test)]
pub(crate) use lifecycle::read_http_response_with_deadline;
use lifecycle::*;
#[cfg(test)]
pub use lifecycle::{background_server_spec, clear_status};
pub use lifecycle::{
    background_server_status, daemon_status_path, ensure_background_server, read_status,
    recover_orphaned_sessions, recover_stale_created_sessions, restart_background_server,
    stop_background_server, write_status, STALE_CREATED_TTL_SECS,
};
pub(crate) use lifecycle::{
    daemon_lifecycle_lock_path, ensure_private_coven_home,
    ensure_windows_supervised_or_private_coven_home, read_status_synchronized,
    socket_path_overflow,
};
#[cfg(unix)]
pub(crate) use lifecycle::{
    recover_stale_scoped_launch_folders, recover_stale_scoped_read_channels,
};
use recovery::*;
pub use recovery::{
    append_daemon_recovery_log, daemon_recovery_log_path, MAX_SOCKET_BODY_BYTES, SOCKET_IO_TIMEOUT,
};
#[cfg(unix)]
pub use recovery::{bind_api_socket, bind_tcp_listener};
#[cfg(all(unix, test))]
pub use recovery::{serve_next_tcp_connection, MAX_TCP_BODY_BYTES};
#[cfg(all(windows, not(test)))]
use runtime::LiveSessionRegistration;
pub use runtime::LiveSessionRuntime;
#[cfg(test)]
use runtime::*;
#[cfg(windows)]
pub use windows::serve_forever;
#[cfg(any(windows, test))]
use windows::*;
#[cfg(windows)]
pub(crate) use windows::{windows_pipe_name, windows_pipe_path};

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
                        let spawned = std::thread::Builder::new()
                            .name("coven-tcp-request".into())
                            .spawn(move || {
                                let result = serve_accepted_tcp_connection(
                                    stream,
                                    &home,
                                    Some(status),
                                    runtime.as_ref(),
                                    &hosts,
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
        let spawn_result = std::thread::Builder::new()
            .name("coven-unix-api".into())
            .spawn(move || {
                match serve_accepted_connection(
                    stream,
                    &conn_home,
                    conn_status,
                    conn_runtime.as_ref(),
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

#[derive(Clone, Copy)]
struct HttpStreamPolicy<'a> {
    host_guard: HostGuard<'a>,
    lifecycle: LifecycleControl,
    configure_stream: Option<&'a dyn Fn() -> Result<()>>,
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
    } = policy;
    let mut reader = BufReader::new(read);
    let request_line = read_http_request_line(&mut reader)?;
    let (method, path) = parse_request_line(&request_line)?;
    let headers = read_http_headers(&mut reader)?;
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
                crate::mobile_memory::gateway::handle_local_control(method, path, body.as_deref())
            }
            _ => None,
        };
        let owner_ipc = OwnerIpcConnection::accepted(guard);
        let response = match local_control.unwrap_or_else(|| {
            crate::api::handle_daemon_request(
                method,
                path,
                coven_home,
                status,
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
    request_diagnostics::checkpoint(Phase::HandlerReturned);
    request_diagnostics::checkpoint(Phase::ResponseBegin);
    write_api_response_conditional(
        &mut write,
        &response,
        method,
        headers.if_none_match.as_deref(),
    )?;
    request_diagnostics::checkpoint(Phase::ResponseReady);
    if hold_for_shutdown {
        Ok(HttpStreamOutcome::HoldForShutdown)
    } else {
        Ok(HttpStreamOutcome::Complete)
    }
}

#[cfg(all(test, windows))]
#[path = "daemon_windows_retained_tests.rs"]
mod windows_retained_tests;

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
mod tests {
    use super::*;

    #[cfg(unix)]
    static DAEMON_TERMINATION_TEST_LOCK: Mutex<()> = Mutex::new(());
    #[cfg(unix)]
    const MIN_TEST_SOCKET_PATH_MARGIN: usize = 16;

    #[cfg(unix)]
    fn unix_socket_path_margin(path: &Path) -> usize {
        let capacity = std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path);
        capacity.saturating_sub(path.as_os_str().as_bytes().len() + 1)
    }

    /// A home under `base` whose `coven.sock` path is exactly `socket_len`
    /// bytes, or `None` when `base` is already too long to get there.
    #[cfg(unix)]
    fn home_with_socket_len(base: &Path, socket_len: usize) -> Option<PathBuf> {
        let fixed = base.as_os_str().as_bytes().len() + "/".len() + "/coven.sock".len();
        let name_len = socket_len.checked_sub(fixed).filter(|len| *len > 0)?;
        Some(base.join("h".repeat(name_len)))
    }

    #[cfg(unix)]
    #[test]
    fn socket_path_overflow_matches_what_bind_accepts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let probe = home_with_socket_len(&base, 200).unwrap();
        let (_, limit) = socket_path_overflow(&probe).expect("200 bytes cannot fit");
        let at_limit = home_with_socket_len(&base, limit).expect("temp dir leaves headroom");
        let over_limit = home_with_socket_len(&base, limit + 1).unwrap();
        assert_eq!(socket_path_overflow(&at_limit), None);
        assert_eq!(socket_path_overflow(&over_limit), Some((limit + 1, limit)));

        // The limit is the kernel's: a socket binds at exactly the limit and
        // not one byte past it.
        for home in [&at_limit, &over_limit] {
            std::fs::create_dir(home)?;
        }
        let bound = UnixListener::bind(daemon_socket_path(&at_limit));
        assert!(bound.is_ok(), "{bound:?}");
        let refused = UnixListener::bind(daemon_socket_path(&over_limit));
        assert!(refused.is_err(), "bind accepted {} bytes", limit + 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn daemon_start_refuses_a_home_whose_socket_cannot_bind() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let probe = home_with_socket_len(&base, 200).unwrap();
        let (_, limit) = socket_path_overflow(&probe).unwrap();
        let long_home = home_with_socket_len(&base, limit + 1).unwrap();
        std::fs::create_dir(&long_home)?;
        let spawned = std::cell::Cell::new(false);
        let error = start_background_server_with_spawn(
            &long_home,
            Path::new("/usr/bin/coven"),
            "now".to_owned(),
            |_| {
                spawned.set(true);
                Ok(1)
            },
        )
        .unwrap_err();
        assert!(!spawned.get(), "no daemon is spawned to fail out of sight");
        let message = format!("{error:#}");
        assert!(
            message.contains(&format!(
                "is {} bytes, but Unix sockets on this platform allow at most {limit}",
                limit + 1
            )) && message.contains("set COVEN_HOME to a shorter directory"),
            "{message}"
        );

        let short_home = base.join("home");
        std::fs::create_dir(&short_home)?;
        start_background_server_with_spawn(
            &short_home,
            Path::new("/usr/bin/coven"),
            "now".to_owned(),
            |_| {
                spawned.set(true);
                Ok(1)
            },
        )?;
        assert!(spawned.get());
        Ok(())
    }

    #[cfg(unix)]
    fn read_bounded_test_request(stream: &mut UnixStream, deadline: Instant) -> Result<String> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(
            deadline
                .saturating_duration_since(Instant::now())
                .max(Duration::from_millis(1)),
        ))?;
        let mut request = String::new();
        stream.read_to_string(&mut request)?;
        Ok(request)
    }

    #[cfg(unix)]
    #[test]
    fn fixture_request_reader_waits_for_a_nonblocking_accepted_stream() -> Result<()> {
        use std::net::Shutdown;

        let (mut reader, mut writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            std::thread::sleep(Duration::from_millis(25));
            writer.write_all(b"GET /health HTTP/1.1\r\n\r\n")?;
            writer.shutdown(Shutdown::Write)
        });

        let request =
            read_bounded_test_request(&mut reader, Instant::now() + Duration::from_secs(1));
        writer.join().expect("delayed request writer")?;

        assert_eq!(request?, "GET /health HTTP/1.1\r\n\r\n");
        Ok(())
    }

    fn test_daemon_status_socket(coven_home: &Path) -> String {
        daemon_startup_status_socket(coven_home).expect("derive test daemon endpoint")
    }

    #[cfg(windows)]
    #[test]
    fn windows_status_staging_defaults_to_coven_home() {
        let coven_home = Path::new(r"C:\coven-home");
        assert_eq!(
            resolve_windows_status_staging_directory(coven_home, None).unwrap(),
            coven_home
        );
        assert_eq!(
            resolve_windows_status_staging_directory(coven_home, Some(std::ffi::OsString::new()))
                .unwrap(),
            coven_home
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_status_staging_requires_an_absolute_path() {
        let error = resolve_windows_status_staging_directory(
            Path::new(r"C:\coven-home"),
            Some(std::ffi::OsString::from("relative")),
        )
        .expect_err("relative staging directory must be rejected");
        assert_eq!(
            error.to_string(),
            "COVEN_WINDOWS_STATUS_STAGING_DIR must be absolute"
        );
    }

    #[test]
    fn external_windows_status_staging_does_not_require_home_acl_rewrite() {
        let coven_home = Path::new(r"C:\isolated\profile\.coven");

        assert!(windows_status_write_requires_private_home(
            coven_home, coven_home
        ));
        assert!(!windows_status_write_requires_private_home(
            coven_home,
            Path::new(r"C:\isolated\status-staging")
        ));
    }

    #[test]
    fn supervised_status_acl_accepts_only_access_allowed_aces() {
        assert!(is_windows_access_allowed_ace_type(0));
        assert!(!is_windows_access_allowed_ace_type(1));
        assert!(!is_windows_access_allowed_ace_type(9));
    }

    #[test]
    fn windows_volume_names_compare_case_insensitively() {
        assert!(same_windows_volume_name(
            std::ffi::OsStr::new(r"\\?\Volume{ABC}\"),
            std::ffi::OsStr::new(r"\\?\volume{abc}\")
        ));
        assert!(!same_windows_volume_name(
            std::ffi::OsStr::new(r"\\?\Volume{ABC}\"),
            std::ffi::OsStr::new(r"\\?\Volume{DEF}\")
        ));
    }

    #[cfg(windows)]
    fn apply_supervised_windows_directory_security(
        path: &Path,
        supervisor_sid: &str,
        staging: bool,
    ) -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
                SE_FILE_OBJECT,
            },
            GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION,
        };

        let owner = current_windows_user_sid()?;
        let owner_sid = owner.to_sddl_string()?;
        let child_only = if staging {
            format!("(A;OIIO;FA;;;{owner_sid})")
        } else {
            String::new()
        };
        let sddl = format!(
            "O:{owner_sid}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{supervisor_sid})(A;OICI;0x001301bf;;;{owner_sid}){child_only}(A;OICI;RC;;;OW)"
        );
        let encoded: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
        let mut descriptor = std::ptr::null_mut();
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                encoded.as_ptr(),
                1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error()).context("convert restrictive test DACL");
        }
        let _descriptor = WindowsLocalAllocation(descriptor);
        let mut dacl_present = 0;
        let mut dacl = std::ptr::null_mut();
        let mut dacl_defaulted = 0;
        if unsafe {
            GetSecurityDescriptorDacl(
                descriptor,
                &mut dacl_present,
                &mut dacl,
                &mut dacl_defaulted,
            )
        } == 0
            || dacl_present == 0
            || dacl.is_null()
        {
            anyhow::bail!("restrictive test descriptor had no DACL");
        }
        let mut encoded_path: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let status = unsafe {
            SetNamedSecurityInfoW(
                encoded_path.as_mut_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner.as_ptr(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            anyhow::bail!("apply restrictive test DACL: Windows error {status}");
        }
        Ok(())
    }

    #[cfg(windows)]
    fn set_current_windows_owner(path: &Path) -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT},
            OWNER_SECURITY_INFORMATION,
        };

        let owner = current_windows_user_sid()?;
        let mut encoded: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let status = unsafe {
            SetNamedSecurityInfoW(
                encoded.as_mut_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                owner.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            anyhow::bail!("apply current test owner: Windows error {status}");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn write_status_uses_external_staging_without_resecuring_existing_home() -> Result<()> {
        const SUPERVISOR_SID: &str = "S-1-5-19";
        let root = tempfile::tempdir()?;
        let profile = root.path().join("profile");
        let coven_home = profile.join(".coven");
        let staging = root.path().join("staging");
        std::fs::create_dir(&profile)?;
        std::fs::create_dir(&coven_home)?;
        std::fs::create_dir(&staging)?;
        set_current_windows_owner(&profile)?;
        set_current_windows_owner(&coven_home)?;
        apply_supervised_windows_directory_security(root.path(), SUPERVISOR_SID, false)?;
        apply_supervised_windows_directory_security(&staging, SUPERVISOR_SID, true)?;
        let status = DaemonStatus {
            pid: 42,
            started_at: "2026-09-10T00:00:00Z".to_owned(),
            socket: windows_pipe_name(&coven_home)?,
            process_creation_time: None,
        };

        write_windows_status(
            &coven_home,
            &status,
            Some(staging.clone().into_os_string()),
            Some(std::ffi::OsString::from(SUPERVISOR_SID)),
            Some(root.path().as_os_str().to_owned()),
        )?;

        assert_eq!(
            parse_daemon_status(
                &coven_client::read_windows_daemon_status_for_lifecycle(&coven_home)
                    .map_err(anyhow::Error::new)?
                    .context("read staged status")?
            )?,
            status
        );
        assert_eq!(std::fs::read_dir(&staging)?.count(), 0);
        Ok(())
    }

    fn write_test_daemon_status_text(coven_home: &Path, contents: &str) -> Result<()> {
        #[cfg(windows)]
        {
            ensure_private_coven_home(coven_home)?;
            coven_client::write_owner_only_windows_daemon_status(coven_home, contents.as_bytes())
                .map_err(anyhow::Error::new)
        }
        #[cfg(not(windows))]
        {
            std::fs::write(daemon_status_path(coven_home), contents)?;
            Ok(())
        }
    }

    #[cfg(windows)]
    fn write_inherited_windows_status(coven_home: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Security::{
            Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT},
            OWNER_SECURITY_INFORMATION,
        };

        let status_path = daemon_status_path(coven_home);
        std::fs::write(&status_path, contents)?;
        let owner = current_windows_user_sid()?;
        let mut status_path: Vec<u16> = status_path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let status = unsafe {
            SetNamedSecurityInfoW(
                status_path.as_mut_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                owner.as_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            anyhow::bail!("failed to set test daemon status owner: Windows error {status}");
        }
        Ok(())
    }

    #[test]
    fn windows_status_probe_passes_a_finite_timeout_to_the_shared_client() {
        let observed_timeout = std::cell::Cell::new(None);
        let status = daemon_status_from_windows_probe("coven-daemon-test.sock", |_, timeout| {
            observed_timeout.set(Some(timeout));
            Ok(Some((
                200,
                br#"{"ok":true,"daemon":{"pid":42,"startedAt":"2026-08-16T00:00:00Z","socket":"coven-daemon-test.sock"}}"#
                    .to_vec(),
                42,
                134_157_822_123_456_789,
            )))
        })
        .expect("parse successful shared probe response")
        .expect("running daemon");

        let observed_timeout = observed_timeout.get().expect("finite probe budget");
        assert!(observed_timeout <= Duration::from_secs(2));
        assert!(observed_timeout > Duration::from_secs(1));
        assert_eq!(status.pid, 42);
        assert_eq!(
            status.process_creation_time.map(|value| value.get()),
            Some(134_157_822_123_456_789)
        );
    }

    #[test]
    fn lifecycle_operation_budgets_separate_startup_from_stop_and_status() -> Result<()> {
        let started = Instant::now();
        for operation in [LifecycleOperation::Start, LifecycleOperation::Restart] {
            let deadline = operation.deadline_at(started)?;
            // Synthetic cold readiness, not a measurement of the failed native run.
            assert_eq!(
                deadline.remaining_at(
                    started + Duration::from_secs(3),
                    "waiting for Coven daemon startup health",
                )?,
                Duration::from_secs(2),
                "{operation:?} must use the reviewed five-second startup budget"
            );
            assert!(deadline
                .remaining_at(started + Duration::from_secs(5), "completing startup")
                .is_err());
        }
        for operation in [LifecycleOperation::Stop, LifecycleOperation::Status] {
            let deadline = operation.deadline_at(started)?;
            assert_eq!(
                deadline.remaining_at(
                    started + Duration::from_millis(1500),
                    "authenticating daemon",
                )?,
                Duration::from_millis(500)
            );
            assert!(
                deadline
                    .remaining_at(started + Duration::from_secs(2), "completing lifecycle")
                    .is_err(),
                "{operation:?} must retain its two-second budget"
            );
        }
        Ok(())
    }

    #[test]
    fn lifecycle_deadline_reuses_one_budget_and_reports_the_expired_phase() {
        let start = Instant::now();
        let deadline = LifecycleDeadline::from_instant(start + Duration::from_millis(100));

        assert_eq!(
            deadline
                .remaining_at(start + Duration::from_millis(40), "authenticating daemon")
                .expect("budget remains"),
            Duration::from_millis(60)
        );
        let error = deadline
            .remaining_at(
                start + Duration::from_millis(100),
                "cleaning up daemon status",
            )
            .expect_err("the original deadline is exhausted");
        assert!(
            error
                .to_string()
                .contains("timed out cleaning up daemon status"),
            "unexpected phase error: {error:#}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn expired_lifecycle_deadline_skips_optional_duplicate_scan_deterministically() {
        let scanned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let scanned_in_diagnostic = std::sync::Arc::clone(&scanned);
        let expired = LifecycleDeadline::from_instant(Instant::now());

        run_optional_lifecycle_diagnostic(expired, move |_| {
            scanned_in_diagnostic.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        assert!(
            !scanned.load(std::sync::atomic::Ordering::SeqCst),
            "an optional process scan started after the lifecycle deadline"
        );
    }

    #[cfg(unix)]
    #[test]
    fn optional_diagnostic_deadline_caps_a_long_lifecycle_deadline() {
        let now = Instant::now();
        let far = LifecycleDeadline::from_instant(now + Duration::from_secs(10));
        assert_eq!(
            optional_diagnostic_deadline(far, now),
            now + OPTIONAL_DIAGNOSTIC_BUDGET,
            "an optional diagnostic must not inherit the whole lifecycle budget"
        );

        let near = LifecycleDeadline::from_instant(now + OPTIONAL_DIAGNOSTIC_BUDGET / 2);
        assert_eq!(
            optional_diagnostic_deadline(near, now),
            near.instant,
            "an optional diagnostic must still end by the lifecycle deadline"
        );
    }

    #[cfg(unix)]
    #[test]
    fn slow_duplicate_scan_returns_within_its_own_budget_not_the_lifecycle_deadline() -> Result<()>
    {
        struct DiagnosticDelayGuard;

        impl Drop for DiagnosticDelayGuard {
            fn drop(&mut self) {
                OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.store(0, std::sync::atomic::Ordering::SeqCst);
            }
        }

        // Shares the injected delay with the restart test above.
        let _guard = DAEMON_TERMINATION_TEST_LOCK.lock().unwrap();
        let temp_dir = tempfile::tempdir()?;
        OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.store(5_000, std::sync::atomic::Ordering::SeqCst);
        let _delay_guard = DiagnosticDelayGuard;
        // A lifecycle deadline well past the injected delay: before coven#1847
        // the scan, and so the lifecycle lock, lasted the full 5 s delay.
        let deadline = LifecycleDeadline::after(Duration::from_secs(10))?;
        let started = Instant::now();

        let home = temp_dir.path().to_path_buf();
        run_optional_lifecycle_diagnostic(deadline, move |scan_deadline| {
            report_unreachable_duplicate_daemons(home, std::process::id(), scan_deadline);
        });

        // Discriminating: ~250 ms when the scan is bounded by its own budget,
        // not before 5 s when it inherits the lifecycle deadline.
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2_500),
            "a slow optional scan held the lifecycle command for {elapsed:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_daemon_scan_refreshes_only_the_fields_the_candidate_filter_reads() {
        use sysinfo::UpdateKind;

        let kind = duplicate_daemon_scan_refresh_kind();
        assert_eq!(kind.cmd(), UpdateKind::Always);
        assert_eq!(kind.environ(), UpdateKind::Always);
        assert!(!kind.cpu() && !kind.memory() && !kind.disk_usage());
        assert_eq!(kind.user(), UpdateKind::Never);
        assert_eq!(kind.exe(), UpdateKind::Never);
        assert_eq!(kind.cwd(), UpdateKind::Never);
    }

    #[cfg(unix)]
    #[test]
    fn targeted_duplicate_scan_still_reports_a_live_matching_process() -> Result<()> {
        const TEST_NAME: &str =
            "daemon::tests::targeted_duplicate_scan_still_reports_a_live_matching_process";
        const CHILD_ENV: &str = "COVEN_TEST_DUPLICATE_SCAN_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            // The stand-in duplicate: stay alive until the parent kills it.
            std::thread::sleep(Duration::from_secs(30));
            return Ok(());
        }

        struct KillOnDrop(std::process::Child);

        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().to_path_buf();
        // Re-run this test binary as the stand-in, with `daemon serve` in its
        // argv (extra --exact filters that match no test) and this home in its
        // environment. It must not be an Apple platform binary such as
        // /bin/sh: macOS withholds their environment from sysinfo whether the
        // scan is targeted or full.
        let child = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", TEST_NAME, "--nocapture", "daemon", "serve"])
            .env(CHILD_ENV, "1")
            .env("COVEN_HOME", &coven_home)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let child = KillOnDrop(child);
        let duplicate_pid = child.0.id();
        let needle = format!("preserved unreachable duplicate daemon pid={duplicate_pid} ");
        let log_path = daemon_recovery_log_path(&coven_home);

        // The scan is a snapshot: retry briefly in case the first one ran
        // before the child had finished exec'ing.
        let give_up = Instant::now() + Duration::from_secs(10);
        loop {
            report_unreachable_duplicate_daemons(
                coven_home.clone(),
                std::process::id(),
                Instant::now() + Duration::from_secs(5),
            );
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            if log.contains(&needle) {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < give_up,
                "the targeted scan never reported live duplicate pid {duplicate_pid}\n{log}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    #[test]
    fn restart_returns_within_deadline_when_optional_diagnostic_scan_is_slow() -> Result<()> {
        struct DiagnosticDelayGuard;

        impl Drop for DiagnosticDelayGuard {
            fn drop(&mut self) {
                OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.store(0, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let _guard = DAEMON_TERMINATION_TEST_LOCK.lock().unwrap();
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "old".to_owned(),
            socket: daemon_socket_path(temp_dir.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));
        // The restart deadline is a budget handed to the code under test, so
        // it must leave the mandatory work (stop, start, recording the startup
        // budget) room under load: at 100ms that work alone could exhaust it
        // and fail the restart before this test's question was asked
        // (coven#1333). The injected delay stays well past the deadline.
        OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.store(5_000, std::sync::atomic::Ordering::SeqCst);
        let _delay_guard = DiagnosticDelayGuard;
        let deadline = LifecycleDeadline::after(Duration::from_secs(1))?;
        let started_at = Instant::now();

        let restarted = restart_background_server_with_controllers_until(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "new".to_owned(),
            &FakeStopController {
                pid_alive: true,
                exited_after_signal: true,
                signal_error: None,
                verified_daemon: true,
                signaled: std::sync::Arc::default(),
            },
            &FakeStartController {
                started,
                running_after_start: true,
            },
            deadline,
        )?;

        assert!(restarted.0);
        // A discriminating threshold: restart returns by its 1s deadline when
        // the optional scan does not block, and not before 5s when it does.
        // The bound sits near the midpoint so jitter cannot cross it.
        let elapsed = started_at.elapsed();
        assert!(
            elapsed < Duration::from_secs(3),
            "optional diagnostic scan delayed restart completion: {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn expired_windows_health_deadline_never_runs_a_fixed_followup_probe() {
        let invoked = std::cell::Cell::new(false);
        let error = daemon_status_from_windows_probe_until(
            "coven-daemon-test.sock",
            LifecycleDeadline::from_instant(Instant::now()),
            |_, _| {
                invoked.set(true);
                Ok::<_, coven_client::ClientError>(None)
            },
        )
        .expect_err("an expired outer deadline must stop before probing");

        assert!(!invoked.get());
        assert!(
            error
                .to_string()
                .contains("timed out probing Windows daemon health"),
            "unexpected timeout phase: {error:#}"
        );
    }

    #[test]
    fn windows_start_wait_does_not_probe_again_after_its_total_budget() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let calls = std::cell::Cell::new(0);
        let started = Instant::now();

        let error = wait_for_windows_running_daemon_with_probe(
            &status,
            Duration::from_millis(20),
            |_, _, _| {
                calls.set(calls.get() + 1);
                std::thread::sleep(Duration::from_millis(25));
                Ok(false)
            },
        )
        .expect_err("the single outer start budget must expire");

        assert_eq!(calls.get(), 1, "no fixed post-deadline probe is allowed");
        // `calls == 1` is what actually proves the behaviour this test names:
        // the budget expired and no further probe was issued. The elapsed bound
        // only has to separate "returned once the in-flight probe finished"
        // from "waited on some long fixed delay afterwards", and the probe
        // itself sleeps 25ms, so a correct run lands near 25-30ms. 100ms left
        // barely any room for scheduler jitter and flaked on a loaded macOS
        // runner; two seconds still catches a regression that reintroduces a
        // fixed post-deadline wait.
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "start readiness materially overshot its 20ms budget: took {elapsed:?}, \
             ceiling is 2s and a correct run lands near the probe's own 25ms sleep"
        );
        assert!(
            error
                .to_string()
                .contains("timed out waiting for Coven daemon startup health"),
            "unexpected timeout phase: {error:#}"
        );
        Ok(())
    }

    #[test]
    fn windows_start_wait_caps_each_probe_to_preserve_retry_budget() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let observed = std::cell::RefCell::new(Vec::new());
        let calls = std::cell::Cell::new(0);

        let ready = wait_for_windows_running_daemon_with_probe(
            &status,
            Duration::from_secs(2),
            |_, _, timeout| {
                observed.borrow_mut().push(timeout);
                let next = calls.get() + 1;
                calls.set(next);
                Ok(next >= 3)
            },
        )?;

        assert!(ready);
        assert_eq!(calls.get(), 3);
        let observed = observed.into_inner();
        assert_eq!(observed.len(), 3);
        assert!(
            observed
                .iter()
                .take(2)
                .all(|timeout| *timeout > Duration::ZERO
                    && *timeout <= WINDOWS_STARTUP_HEALTH_PROBE_SLICE),
            "startup probes must stay capped so retries preserve the outer lifecycle budget: {observed:?}"
        );
        Ok(())
    }

    #[test]
    fn windows_start_wait_retries_response_pending_until_health_arrives() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let calls = std::cell::Cell::new(0);

        let ready = wait_for_windows_running_daemon_with_identity_probe_until(
            &status,
            LifecycleDeadline::after(Duration::from_secs(1))?,
            |_, _| {
                let next = calls.get() + 1;
                calls.set(next);
                if next < 3 {
                    Err(anyhow::Error::new(
                        coven_client::ClientError::InvalidHttpResponse(
                            coven_client::EMPTY_RESPONSE_TIMEOUT_MESSAGE.to_owned(),
                        ),
                    ))
                } else {
                    Ok(Some(status.clone()))
                }
            },
        )?;

        assert_eq!(ready, status);
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[test]
    fn windows_start_wait_timeout_retains_last_readiness_phase() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let deadline = LifecycleDeadline::after(Duration::from_secs(1))?;
        let error =
            wait_for_windows_running_daemon_with_identity_probe_until(&status, deadline, |_, _| {
                std::thread::sleep(deadline.instant.saturating_duration_since(Instant::now()));
                Err(anyhow::Error::new(
                    coven_client::ClientError::InvalidHttpResponse(
                        coven_client::EMPTY_RESPONSE_TIMEOUT_MESSAGE.to_owned(),
                    ),
                ))
            })
            .expect_err("exhausted readiness budget");
        assert!(
            format!("{error:#}").contains("last_readiness=no-response-bytes"),
            "{error:#}"
        );
        Ok(())
    }

    #[test]
    fn startup_child_observation_reports_exit_without_signaling() -> Result<()> {
        let executable = std::env::current_exe()?;
        let mut child = Command::new(executable)
            .args([
                "--list",
                "startup_child_observation_reports_exit_without_signaling",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let exited = child.wait()?;
        assert!(exited.success());
        let controller = SystemDaemonStartController::default();
        *controller.child.lock().unwrap() = Some(child);
        assert_eq!(controller.child_observation(), "child=exited code=0");
        Ok(())
    }

    #[test]
    fn windows_start_wait_retries_pre_connect_timeout_until_health_arrives() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let calls = std::cell::Cell::new(0);

        let ready = wait_for_windows_running_daemon_with_identity_probe_until(
            &status,
            LifecycleDeadline::after(Duration::from_secs(1))?,
            |_, _| {
                let next = calls.get() + 1;
                calls.set(next);
                if next < 3 {
                    Err(anyhow::Error::new(coven_client::ClientError::Io {
                        operation: coven_client::WINDOWS_CONNECT_OPERATION,
                        source: std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out connecting to Coven daemon pipe",
                        ),
                    }))
                } else {
                    Ok(Some(status.clone()))
                }
            },
        )?;

        assert_eq!(ready, status);
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[test]
    fn windows_start_wait_does_not_retry_unrelated_io_errors() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;
        let calls = std::cell::Cell::new(0);

        let result = wait_for_windows_running_daemon_with_identity_probe_until(
            &status,
            LifecycleDeadline::after(Duration::from_secs(1))?,
            |_, _| {
                calls.set(calls.get() + 1);
                Err(anyhow::Error::new(coven_client::ClientError::Io {
                    operation: coven_client::WINDOWS_CONNECT_OPERATION,
                    source: std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "access denied",
                    ),
                }))
            },
        );

        assert!(result.is_err());
        assert_eq!(calls.get(), 1);
        Ok(())
    }

    #[test]
    fn stop_cleanup_does_not_run_after_the_outer_lifecycle_deadline() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 42,
            started_at: "2026-08-16T00:00:00Z".to_owned(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;
        let socket_path = daemon_socket_path(temp_dir.path());
        let socket_marker = b"synthetic cleanup sentinel";
        std::fs::write(&socket_path, socket_marker)?;

        // Enter the actual cleanup phase with an expired deadline; status I/O
        // and shared-runner scheduling must not decide which phase is tested.
        let error = clear_status_and_socket_until(
            temp_dir.path(),
            LifecycleDeadline::from_instant(Instant::now()),
        )
        .expect_err("cleanup must not start after the original stop budget");

        assert!(
            error
                .to_string()
                .contains("timed out cleaning up Coven daemon lifecycle state"),
            "unexpected timeout phase: {error:#}"
        );
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        assert_eq!(std::fs::read(&socket_path)?, socket_marker);
        clear_status_and_socket(temp_dir.path())?;
        assert_eq!(read_status(temp_dir.path())?, None);
        assert!(!socket_path.exists());
        Ok(())
    }

    #[test]
    fn stop_with_expired_outer_deadline_preserves_status_without_signaling() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 42,
            started_at: "2026-08-16T00:00:00Z".to_owned(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;
        let signaled = std::sync::Arc::default();
        let controller = FakeStopController {
            pid_alive: true,
            exited_after_signal: true,
            signal_error: None,
            verified_daemon: true,
            signaled: std::sync::Arc::clone(&signaled),
        };
        let error = stop_background_server_with_controller_until(
            temp_dir.path(),
            &controller,
            LifecycleDeadline::from_instant(Instant::now()),
        )
        .expect_err("an expired outer deadline must stop before reading status");

        assert_eq!(
            error.to_string(),
            "timed out reading Coven daemon lifecycle status"
        );
        assert_eq!(*signaled.lock().unwrap(), 0);
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[test]
    fn windows_status_probe_preserves_unavailable_as_not_running() {
        let status = daemon_status_from_windows_probe("coven-daemon-test.sock", |_, _| {
            Ok::<_, coven_client::ClientError>(None)
        })
        .expect("an unavailable owner-safe connection is not an error");

        assert_eq!(status, None);
    }

    #[test]
    fn windows_status_probe_rejects_health_identity_not_bound_to_pipe_server() {
        for (body, server_pid, server_creation_time) in [
            (
                br#"{"ok":true,"daemon":{"pid":41,"startedAt":"now","socket":"coven-daemon-test.sock","processCreationTime":"134157822123456789"}}"#.as_slice(),
                42,
                134_157_822_123_456_789,
            ),
            (
                br#"{"ok":true,"daemon":{"pid":42,"startedAt":"now","socket":"other-profile.sock","processCreationTime":"134157822123456789"}}"#.as_slice(),
                42,
                134_157_822_123_456_789,
            ),
            (
                br#"{"ok":true,"daemon":{"pid":42,"startedAt":"now","socket":"coven-daemon-test.sock","processCreationTime":"134157822123456788"}}"#.as_slice(),
                42,
                134_157_822_123_456_789,
            ),
        ] {
            let result = daemon_status_from_windows_probe("coven-daemon-test.sock", |_, _| {
                Ok(Some((
                    200,
                    body.to_vec(),
                    server_pid,
                    server_creation_time,
                )))
            });
            assert!(result.is_err(), "accepted unbound health body");
        }
    }

    #[test]
    fn windows_recorded_status_matches_only_its_authenticated_process_identity() -> Result<()> {
        let legacy = parse_daemon_status(&windows_status_fixture(None))?;
        let recorded = parse_daemon_status(&windows_status_fixture(Some("134157822123456789")))?;
        let matching = parse_daemon_status(&windows_status_fixture(Some("134157822123456789")))?;
        let reused = parse_daemon_status(&windows_status_fixture(Some("134157822123456790")))?;

        assert!(windows_status_matches_authenticated_health(
            &recorded, &matching
        ));
        assert!(!windows_status_matches_authenticated_health(
            &recorded, &reused
        ));
        assert!(
            windows_status_matches_authenticated_health(&legacy, &matching),
            "an authenticated health response may resolve a legacy record"
        );
        assert_eq!(
            resolved_windows_daemon_status(&legacy, &matching),
            Some(matching.clone()),
            "secure health resolution should migrate the legacy fingerprint"
        );
        assert_eq!(resolved_windows_daemon_status(&recorded, &reused), None);
        Ok(())
    }

    #[test]
    fn windows_daemon_token_storage_is_word_aligned_and_covers_requested_bytes() {
        for requested_bytes in [1, 3, 8, 31, 257] {
            let mut buffer = WindowsTokenBuffer::new(requested_bytes);
            assert_eq!(
                buffer.as_mut_ptr() as usize % std::mem::align_of::<usize>(),
                0
            );
            assert!(buffer.byte_capacity() >= requested_bytes);
        }
    }

    #[test]
    fn named_pipe_sddl_sets_token_user_as_owner_and_preserves_owner_only_dacl() {
        assert_eq!(
            owner_only_pipe_sddl("S-1-5-21-42"),
            "O:S-1-5-21-42D:(A;;GA;;;OW)"
        );
    }

    #[test]
    fn owner_only_windows_directory_dacl_inherits_to_children() {
        assert_eq!(
            WINDOWS_OWNER_ONLY_DIRECTORY_DACL_SDDL,
            "D:P(A;OICI;GA;;;OW)"
        );
    }

    #[test]
    fn daemon_store_initialization_prepares_request_connections() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        initialize_daemon_store(temp_dir.path())?.close()?;
        let store_path = temp_dir.path().join("coven.sqlite3");
        let conn = crate::store::open_initialized_store(&store_path)?;
        assert!(crate::store::list_sessions(&conn)?.is_empty());
        let hub_id: String = conn.query_row(
            "SELECT value FROM store_meta WHERE key = ?1",
            [crate::hub::HUB_ID_META_KEY],
            |row| row.get(0),
        )?;
        assert!(hub_id.starts_with("hub_"));

        initialize_daemon_store(temp_dir.path())?.close()?;
        let health = crate::api::handle_request("GET", "/health", temp_dir.path(), None)?;
        assert_eq!(health.status, 200);
        let health: serde_json::Value = serde_json::from_str(&health.body)?;
        assert_eq!(health["hub"]["hubId"], hub_id);
        assert_eq!(health["hub"]["nodesTotal"], 0);
        assert_eq!(health["hub"]["nodesAvailable"], 0);

        let summary = crate::hub::hub_health_summary(temp_dir.path())?;
        assert_eq!(summary["hubId"], hub_id);
        assert_eq!(summary["nodesTotal"], 0);
        assert_eq!(summary["nodesAvailable"], 0);

        let status = crate::hub::hub_status(temp_dir.path())?;
        assert_eq!(status.status, 200);
        let status: serde_json::Value = serde_json::from_str(&status.body)?;
        assert_eq!(status["hubId"], hub_id);
        assert_eq!(status["nodesTotal"], 0);
        assert_eq!(status["nodesAvailable"], 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn api_listener_wait_observes_pending_connections_without_consuming_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("wait.sock");
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        assert!(!wait_for_api_connection(&listener));
        let _client = UnixStream::connect(&path)?;
        assert!(wait_for_api_connection(&listener));
        listener.accept()?;
        assert!(!wait_for_api_connection(&listener));

        let tcp = std::net::TcpListener::bind("127.0.0.1:0")?;
        tcp.set_nonblocking(true)?;
        let _peer = std::net::TcpStream::connect(tcp.local_addr()?)?;
        assert!(wait_for_api_connection(&tcp));
        tcp.accept()?;
        assert!(!wait_for_api_connection(&tcp));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn termination_signal_requests_graceful_cleanup_instead_of_immediate_exit() {
        let _test_lock = DAEMON_TERMINATION_TEST_LOCK
            .lock()
            .expect("termination test lock");
        DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
        handle_termination_signal(libc::SIGTERM);
        assert!(daemon_termination_requested());
        DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
    }

    #[cfg(windows)]
    #[test]
    fn windows_daemon_startup_fails_closed_when_lifetime_job_assignment_fails() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let error = serve_forever_with_lifetime_job_installer(
            temp_dir.path(),
            "2026-08-11T00:00:00Z".to_string(),
            None,
            &[],
            || {
                install_daemon_lifetime_job_with(|_, _| {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "injected assignment refusal",
                    ))
                })
            },
        )
        .expect_err("daemon startup must reject a missing lifetime Job");

        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("failed to assign Coven daemon to its lifetime Job"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("injected assignment refusal"),
            "{diagnostic}"
        );
        assert_eq!(
            read_status(temp_dir.path())?,
            None,
            "failed lifetime Job assignment published daemon readiness"
        );
        Ok(())
    }

    #[test]
    fn daemon_store_initialization_degrades_health_for_malformed_privacy_config() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::write(
            temp_dir.path().join("privacy.toml"),
            "log_retention_days = \"broken\"\n",
        )?;

        initialize_daemon_store(temp_dir.path())?.close()?;

        let health = crate::api::handle_request("GET", "/health", temp_dir.path(), None)?;
        assert_eq!(health.status, 200);
        let health: serde_json::Value = serde_json::from_str(&health.body)?;
        assert_eq!(health["storage"]["status"], "degraded");
        assert_eq!(
            health["storage"]["lastMaintenanceError"],
            "storage health unavailable"
        );
        assert!(!health
            .to_string()
            .contains(temp_dir.path().to_string_lossy().as_ref()));

        let hub_status = crate::hub::hub_status(temp_dir.path())?;
        assert_eq!(hub_status.status, 200);
        Ok(())
    }

    #[test]
    fn is_client_disconnect_detects_wrapped_broken_pipe() {
        // The response-write path wraps the io error in `.context(...)`, so the
        // disconnect kind sits below the head of the chain — the classifier must
        // still find it.
        let io = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe");
        let wrapped = anyhow::Error::new(io).context("failed to write HTTP response");
        assert!(is_client_disconnect(&wrapped));

        for kind in [
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::ConnectionAborted,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::WriteZero,
        ] {
            let err = anyhow::Error::new(std::io::Error::new(kind, "peer gone"));
            assert!(is_client_disconnect(&err), "{kind:?} should be benign");
        }
    }

    struct NeverReady;

    impl Read for NeverReady {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
        }
    }

    #[test]
    fn is_client_disconnect_ignores_real_faults() {
        // A genuine server-side error must still be logged.
        let logic = anyhow::anyhow!("live session registry lock poisoned");
        assert!(!is_client_disconnect(&logic));

        // A non-disconnect io error (e.g. timeout while the peer is alive) is not
        // classified as a benign hang-up — keep those visible.
        let timed_out = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "read timed out",
        ))
        .context("handling request");
        assert!(!is_client_disconnect(&timed_out));
    }

    #[test]
    fn http_response_reader_stops_at_content_length_without_eof() -> Result<()> {
        let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: keep-alive\r\n\r\n{\"ok\":true}";
        let mut reader = std::io::Cursor::new(response);

        let (status, body) =
            read_http_response_with_deadline(&mut reader, Duration::from_millis(100), 1024)?;

        assert_eq!(status, 200);
        assert_eq!(body, br#"{"ok":true}"#);
        Ok(())
    }

    #[test]
    fn http_response_reader_times_out_when_peer_never_responds() {
        // This reader always WouldBlocks: the deadline is the only possible
        // exit. A wall-clock promptness assertion would also time scheduling.
        let error =
            read_http_response_with_deadline(&mut NeverReady, Duration::from_millis(30), 1024)
                .unwrap_err();

        assert!(error.to_string().contains("timed out"), "got: {error:#}");
    }

    #[cfg(unix)]
    #[test]
    fn owner_local_lifecycle_shutdown_requires_the_exact_serving_identity() -> Result<()> {
        let _test_lock = DAEMON_TERMINATION_TEST_LOCK
            .lock()
            .expect("termination test lock");
        let temp = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 42,
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: daemon_socket_path(temp.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let wrong = DaemonStatus {
            pid: 43,
            ..status.clone()
        };
        let body = serde_json::json!({
            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
            "daemon": wrong,
        })
        .to_string();
        let request = format!(
            "POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\nHost: coven\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut input = std::io::Cursor::new(request.into_bytes());
        let mut output = Vec::new();
        DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);

        let outcome = handle_http_stream_with_lifecycle(
            &mut input,
            &mut output,
            temp.path(),
            Some(status),
            &crate::api::NoopSessionRuntime,
            Some(MAX_SOCKET_BODY_BYTES),
            HttpStreamPolicy {
                host_guard: HostGuard::Disabled,
                lifecycle: LifecycleControl::OwnerLocal,
                configure_stream: None,
            },
        )?;

        assert_eq!(outcome, HttpStreamOutcome::Complete);
        assert!(String::from_utf8(output)?.starts_with("HTTP/1.1 409 Conflict\r\n"));
        assert!(!daemon_termination_requested());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn owner_local_lifecycle_shutdown_holds_its_authenticated_connection() -> Result<()> {
        let _test_lock = DAEMON_TERMINATION_TEST_LOCK
            .lock()
            .expect("termination test lock");
        let temp = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 42,
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: daemon_socket_path(temp.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let body = serde_json::json!({
            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
            "daemon": status,
        })
        .to_string();
        let request = format!(
            "POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\nHost: coven\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut input = std::io::Cursor::new(request.into_bytes());
        let mut output = Vec::new();
        DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);

        let outcome = handle_http_stream_with_lifecycle(
            &mut input,
            &mut output,
            temp.path(),
            Some(status),
            &crate::api::NoopSessionRuntime,
            Some(MAX_SOCKET_BODY_BYTES),
            HttpStreamPolicy {
                host_guard: HostGuard::Disabled,
                lifecycle: LifecycleControl::OwnerLocal,
                configure_stream: None,
            },
        )?;

        assert_eq!(outcome, HttpStreamOutcome::HoldForShutdown);
        assert!(String::from_utf8(output)?.starts_with("HTTP/1.1 202 Accepted\r\n"));
        assert!(
            !daemon_termination_requested(),
            "shutdown cannot begin before the authenticated connection is retained"
        );
        let (server, _client) = UnixStream::pair()?;
        let retained = Mutex::new(Vec::new());
        retain_shutdown_connection(&retained, server);
        assert!(daemon_termination_requested());
        assert_eq!(retained.into_inner().expect("retained lock").len(), 1);
        DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
        Ok(())
    }

    #[test]
    fn serve_lock_is_exclusive_and_reusable() -> Result<()> {
        let home = tempfile::tempdir()?;
        // First acquisition holds the exclusive serve lock.
        let first = acquire_serve_lock(home.path())?;
        // A second acquisition while the first is held must fail — this is what
        // stops a duplicate daemon from contending for the SQLite store.
        assert!(
            acquire_serve_lock(home.path()).is_err(),
            "second serve lock acquisition must fail while the first is held"
        );
        // Releasing the lock lets the next daemon take it — it never wedges shut.
        drop(first);
        // The suite forks constantly (fixtures shell out to `git`, probes, and
        // sh). FD_CLOEXEC only takes effect at `exec`, so between `fork` and
        // `exec` a sibling test's child inherits this descriptor and holds the
        // flock. That is an in-process artifact — a real daemon never shares an
        // address space with the releasing process — so retry against a
        // deadline rather than asserting on the first attempt.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let second = loop {
            match try_acquire_serve_lock(home.path())? {
                Some(lock) => break lock,
                None => {
                    if std::time::Instant::now() >= deadline {
                        anyhow::bail!("lock should be reacquirable once released");
                    }
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
            }
        };
        drop(second);
        Ok(())
    }

    #[test]
    fn reset_pipe_reservation_retains_every_supported_identity_until_release() -> Result<()> {
        struct TrackedReservation(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for TrackedReservation {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let names = ["v2", "v1", "v0"];
        let attempted = std::cell::RefCell::new(Vec::new());
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reservations = reserve_windows_pipe_identities(&names, |name| {
            attempted.borrow_mut().push(name.to_owned());
            Ok(Some(TrackedReservation(released.clone())))
        })?
        .expect("all identities were available");

        assert_eq!(&*attempted.borrow(), &names);
        assert_eq!(released.load(Ordering::SeqCst), 0);
        drop(reservations);
        assert_eq!(released.load(Ordering::SeqCst), names.len());
        Ok(())
    }

    #[test]
    fn reset_pipe_reservation_releases_partial_handles_on_legacy_collision() -> Result<()> {
        struct TrackedReservation(std::sync::Arc<std::sync::atomic::AtomicUsize>);
        impl Drop for TrackedReservation {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let names = ["v2", "v1", "v0"];
        let attempted = std::cell::Cell::new(0);
        let released = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reservations = reserve_windows_pipe_identities(&names, |_| {
            let index = attempted.get();
            attempted.set(index + 1);
            if index == 1 {
                Ok(None)
            } else {
                Ok(Some(TrackedReservation(released.clone())))
            }
        })?;

        assert!(reservations.is_none());
        assert_eq!(attempted.get(), 2);
        assert_eq!(released.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn reset_transport_probe_bounds_an_unresponsive_socket() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir()?;
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = daemon_socket_path(home.path());
        let _listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        // The bound belongs to the probe under test. The bound socket never
        // serves a response, so no successful response races this timeout.
        let error =
            unix_daemon_transport_is_occupied_with_timeout(home.path(), Duration::from_millis(50))
                .unwrap_err();

        assert!(
            format!("{error:#}").contains("timed out"),
            "unexpected probe failure: {error:#}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn daemon_locks_refuse_symlinks_without_mutating_the_target() -> Result<()> {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let home = tempfile::tempdir()?;
        let outside = tempfile::NamedTempFile::new()?;
        outside
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o640))?;
        symlink(outside.path(), daemon_lifecycle_lock_path(home.path()))?;

        assert!(acquire_daemon_lifecycle_lock(home.path()).is_err());
        assert_eq!(
            outside.as_file().metadata()?.permissions().mode() & 0o777,
            0o640
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn contended_start_waiter_rechecks_identity_after_holder_releases_lock() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = canonical_lifecycle_home(temp.path())?;
        let holder = acquire_daemon_lifecycle_lock(&home)?;
        let stop = FakeStopController {
            pid_alive: true,
            exited_after_signal: false,
            signal_error: None,
            verified_daemon: true,
            signaled: std::sync::Arc::default(),
        };
        let start = FakeStartController {
            started: std::sync::Arc::default(),
            running_after_start: true,
        };
        let ensure = |deadline| {
            ensure_background_server_with_controllers_until(
                &home,
                Path::new("/unused/coven"),
                "fixture".to_owned(),
                &stop,
                &start,
                deadline,
            )
        };
        let first = ensure(LifecycleOperation::Start.deadline()?)?;
        let second = std::thread::scope(|scope| -> Result<DaemonStatus> {
            let (attempted, received) = std::sync::mpsc::channel();
            let home = &home;
            let waiter = scope.spawn(move || -> Result<DaemonStatus> {
                // Independent open; prove contention before the holder may release.
                let deadline = LifecycleOperation::Start.deadline()?;
                let file = crate::state_lock::open_lock_file(&daemon_lifecycle_lock_path(home))?;
                let err = file.try_lock_exclusive().expect_err("holder must own lock");
                assert!(crate::state_lock::is_lock_contended(&err));
                drop(file);
                attempted.send(())?;
                let _lock = acquire_daemon_lifecycle_lock_until(home, deadline)?;
                ensure(deadline)
            });
            received.recv()?;
            drop(holder);
            waiter.join().expect("waiter panicked")
        })?;
        assert_eq!(first, second);
        assert_eq!(*start.started.lock().unwrap(), 1);
        assert_eq!(*stop.signaled.lock().unwrap(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn expired_waiter_on_one_profile_does_not_block_another_profile() -> Result<()> {
        let busy = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        let _holder = acquire_daemon_lifecycle_lock(busy.path())?;
        std::thread::scope(|scope| {
            scope
                .spawn(|| -> Result<()> {
                    let expired = LifecycleDeadline::from_instant(Instant::now());
                    let result = acquire_daemon_lifecycle_lock_until(busy.path(), expired);
                    let err = result.err().expect("busy lock at expired deadline");
                    assert!(err
                        .to_string()
                        .contains("waiting for Coven daemon lifecycle lock"));
                    let _independent = acquire_daemon_lifecycle_lock_until(
                        other.path(),
                        LifecycleOperation::Status.deadline()?,
                    )?;
                    Ok(())
                })
                .join()
                .expect("waiter panicked")
        })
    }

    #[cfg(unix)]
    #[test]
    fn duplicate_daemon_candidate_rejects_threads_but_accepts_processes() {
        use std::ffi::OsString;
        use sysinfo::ThreadKind;

        let coven_home = Path::new("/home/coven");
        let cmd = [
            OsString::from("coven"),
            OsString::from("daemon"),
            OsString::from("serve"),
        ];
        let environ = [OsString::from("COVEN_HOME=/home/coven")];

        assert!(process_is_unreachable_duplicate_daemon_candidate(
            42, 41, None, &cmd, &environ, coven_home,
        ));
        for thread_kind in [ThreadKind::Userland, ThreadKind::Kernel] {
            assert!(
                !process_is_unreachable_duplicate_daemon_candidate(
                    42,
                    41,
                    Some(thread_kind),
                    &cmd,
                    &environ,
                    coven_home,
                ),
                "{thread_kind:?} thread must not be a duplicate-daemon candidate"
            );
        }
    }

    #[test]
    fn seeds_trust_for_new_dir_into_missing_config() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let config = home.path().join(".claude.json");
        assert!(!config.exists());

        ensure_dir_trusted_in_config(&config, work.path().to_str().unwrap());

        let key = std::fs::canonicalize(work.path())?
            .to_string_lossy()
            .into_owned();
        let root: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config)?)?;
        assert_eq!(
            root["projects"][&key]["hasTrustDialogAccepted"],
            serde_json::json!(true)
        );
        Ok(())
    }

    #[test]
    fn seeding_trust_preserves_existing_config() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let config = home.path().join(".claude.json");
        std::fs::write(
            &config,
            serde_json::to_string(&serde_json::json!({
                "numStartups": 7,
                "projects": {
                    "/some/other/repo": { "hasTrustDialogAccepted": true, "ignorePatterns": ["x"] }
                }
            }))?,
        )?;

        ensure_dir_trusted_in_config(&config, work.path().to_str().unwrap());

        let key = std::fs::canonicalize(work.path())?
            .to_string_lossy()
            .into_owned();
        let root: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config)?)?;
        // Untouched siblings survive...
        assert_eq!(root["numStartups"], serde_json::json!(7));
        assert_eq!(
            root["projects"]["/some/other/repo"]["ignorePatterns"],
            serde_json::json!(["x"])
        );
        // ...and the new dir is now trusted.
        assert_eq!(
            root["projects"][&key]["hasTrustDialogAccepted"],
            serde_json::json!(true)
        );
        Ok(())
    }

    #[test]
    fn seeding_trust_is_noop_when_already_trusted() -> Result<()> {
        let home = tempfile::tempdir()?;
        let work = tempfile::tempdir()?;
        let config = home.path().join(".claude.json");
        let key = std::fs::canonicalize(work.path())?
            .to_string_lossy()
            .into_owned();
        // Pre-trusted, with a sibling field that must not be disturbed.
        std::fs::write(
            &config,
            serde_json::to_string(&serde_json::json!({
                "projects": { &key: { "hasTrustDialogAccepted": true, "allowedTools": ["Bash"] } }
            }))?,
        )?;
        let before = std::fs::read_to_string(&config)?;

        ensure_dir_trusted_in_config(&config, work.path().to_str().unwrap());

        // Already trusted → file left byte-for-byte unchanged (no rewrite).
        assert_eq!(std::fs::read_to_string(&config)?, before);
        Ok(())
    }

    #[test]
    fn output_observer_coalesces_callbacks_and_flushes_before_exit() -> Result<()> {
        // UTF-8 boundary safety lives in pty_runner::drain_detached_output
        // now (see its tests). The writer may combine adjacent chunks, but
        // every accepted byte must be persisted before the terminal event.
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let session = session_record("buffered");
        crate::store::insert_session(&conn, &session)?;

        let observer = output_observer(temp_dir.path().to_path_buf(), session.id.clone());
        let pty_runner::DetachedPtyObserver {
            mut on_output,
            on_exit,
        } = observer;

        // The drain layer would only ever hand us valid-UTF-8 slices,
        // so simulate that: a complete emoji and then a plain ASCII
        // chunk, each fully decodable on its own.
        on_output("🎉".as_bytes().to_vec());
        on_output(b" done".to_vec());
        on_exit(pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        });

        let events = crate::store::list_events(&conn, &session.id)?;
        let mut decoded = String::new();
        for event in events.iter().filter(|e| e.kind == "output") {
            let payload: serde_json::Value = serde_json::from_str(&event.payload_json)?;
            if let Some(text) = payload.get("data").and_then(|v| v.as_str()) {
                decoded.push_str(text);
            }
        }
        assert_eq!(decoded, "🎉 done");
        Ok(())
    }

    #[test]
    fn startup_timeout_observer_marks_running_session_failed_with_diagnostic() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut session = session_record("startup-timeout");
        session.status = "running".to_string();
        crate::store::insert_session(&conn, &session)?;

        let observer = output_observer(temp_dir.path().to_path_buf(), session.id.clone());
        let pty_runner::DetachedPtyObserver {
            mut on_output,
            on_exit,
        } = observer;
        on_output(
            b"Coven stopped the detached PTY: no meaningful output was produced before the startup timeout (50 ms).\n"
                .to_vec(),
        );
        on_exit(pty_runner::PtyRunResult {
            status: "failed",
            exit_code: None,
        });

        let persisted = crate::store::get_session(&conn, &session.id)?.unwrap();
        assert_eq!(persisted.status, "failed");
        assert_eq!(persisted.exit_code, None);
        let events = crate::store::list_events(&conn, &session.id)?;
        assert!(events.iter().any(|event| {
            event.kind == "output" && event.payload_json.contains("no meaningful output")
        }));
        assert!(events.iter().any(|event| {
            event.kind == "exit"
                && event.payload_json.contains("failed")
                && event.payload_json.contains("null")
        }));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_detached_pty_success_persists_marker_and_completed_exit() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("home");
        std::fs::create_dir_all(&coven_home)?;
        let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
        let session = session_record("native-pty-success");
        crate::store::insert_session(&conn, &session)?;
        let trace_file = temp_dir.path().join("query-trace.txt");
        let command = pty_runner::windows_detached_stub_command(
            temp_dir.path(),
            "queries",
            Some(&trace_file),
        )?;
        let observer = output_observer(coven_home.clone(), session.id.clone());

        let _detached = pty_runner::spawn_detached_with_observer_for_test(
            &command,
            observer,
            Duration::from_secs(5),
        )?;
        let persisted =
            wait_for_session_status(&conn, &session.id, "completed", Duration::from_secs(10))?;

        assert_eq!(persisted.exit_code, Some(0));
        wait_for_session_event(&conn, &session.id, "exit", Duration::from_secs(3))?;
        let events = crate::store::list_events(&conn, &session.id)?;
        let payloads = events
            .iter()
            .map(|event| event.payload_json.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(payloads.contains("WINDOWS_PTY_STUB_OK_🎉"), "{payloads}");
        for query in ["\\u001b[6n", "\\u001b[c", "\\u001b[0c", "\\u001b[5n"] {
            assert!(!payloads.contains(query), "query leaked: {query:?}");
        }
        assert!(events.iter().any(|event| {
            event.kind == "exit"
                && event.payload_json.contains("completed")
                && event.payload_json.contains("0")
        }));
        let trace = std::fs::read_to_string(trace_file)?;
        assert!(trace.starts_with("started mode="), "{trace:?}");
        for stage in ["cpr", "da", "status", "da0"] {
            assert!(trace.lines().any(|line| line == stage), "{trace:?}");
        }
        std::fs::remove_file(temp_dir.path().join("windows-detached-pty-stub.exe"))
            .context("native PTY stub executable remained in use after completed exit")?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn native_detached_pty_timeout_persists_failed_exit_and_kills_tree() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let coven_home = temp_dir.path().join("home");
        std::fs::create_dir_all(&coven_home)?;
        let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
        let session = session_record("native-pty-timeout");
        crate::store::insert_session(&conn, &session)?;
        let pid_file = temp_dir.path().join("descendant.pid");
        let command =
            pty_runner::windows_detached_stub_command(temp_dir.path(), "timeout", Some(&pid_file))?;
        let observer = output_observer(coven_home.clone(), session.id.clone());

        let _detached = pty_runner::spawn_detached_with_observer_for_test(
            &command,
            observer,
            Duration::from_secs(2),
        )?;
        let persisted =
            wait_for_session_status(&conn, &session.id, "failed", Duration::from_secs(10))?;
        let descendant_pid: u32 = std::fs::read_to_string(&pid_file)?.trim().parse()?;

        assert_eq!(persisted.exit_code, None);
        wait_for_session_event(&conn, &session.id, "exit", Duration::from_secs(3))?;
        let events = crate::store::list_events(&conn, &session.id)?;
        let payloads = events
            .iter()
            .map(|event| event.payload_json.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(payloads.contains("no meaningful output"), "{payloads}");
        assert!(!payloads.contains("\\u001b[6n"), "{payloads}");
        assert!(events.iter().any(|event| {
            event.kind == "exit"
                && event.payload_json.contains("failed")
                && event.payload_json.contains("null")
        }));
        assert!(
            wait_for_windows_process_exit(descendant_pid, Duration::from_secs(3)),
            "startup timeout left descendant process {descendant_pid} running"
        );
        std::fs::remove_file(temp_dir.path().join("windows-detached-pty-stub.exe"))
            .context("native PTY stub executable remained in use after timeout")?;
        Ok(())
    }

    #[cfg(windows)]
    fn wait_for_session_status(
        conn: &rusqlite::Connection,
        session_id: &str,
        expected: &str,
        timeout: Duration,
    ) -> Result<crate::store::SessionRecord> {
        let deadline = Instant::now() + timeout;
        loop {
            let session = crate::store::get_session(conn, session_id)?
                .with_context(|| format!("session {session_id} disappeared during PTY test"))?;
            if session.status == expected {
                return Ok(session);
            }
            if Instant::now() >= deadline {
                anyhow::bail!(
                    "session {session_id} stayed {:?}; expected {expected:?}",
                    session.status
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    fn wait_for_session_event(
        conn: &rusqlite::Connection,
        session_id: &str,
        kind: &str,
        timeout: Duration,
    ) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            if crate::store::list_events(conn, session_id)?
                .iter()
                .any(|event| event.kind == kind)
            {
                return Ok(());
            }
            if Instant::now() >= deadline {
                anyhow::bail!("session {session_id} never recorded {kind:?} event");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(windows)]
    fn wait_for_windows_process_exit(pid: u32, timeout: Duration) -> bool {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_OBJECT_0},
            System::Threading::{OpenProcess, WaitForSingleObject},
        };
        // SAFETY: the checked process handle is closed exactly once.
        unsafe {
            const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
            let process = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
            if process == 0 as _ {
                return true;
            }
            let milliseconds = timeout.as_millis().min(u32::MAX as u128) as u32;
            let result = WaitForSingleObject(process, milliseconds);
            CloseHandle(process);
            result == WAIT_OBJECT_0
        }
    }

    #[test]
    fn live_runtime_rejects_stream_launch_for_non_stream_capable_harness() {
        let runtime = LiveSessionRuntime::default();
        let launch = crate::api::SessionLaunch {
            stream_text: false,
            id: "session-x".to_string(),
            project_root: "/tmp/x".to_string(),
            cwd: "/tmp/x".to_string(),
            harness: "codex".to_string(),
            model: None,
            launch_mode: crate::harness::HarnessLaunchMode::Stream,
            launch_policy: None,
            prompt: "hello".to_string(),
            title: "stream codex (should be rejected)".to_string(),
            conversation: None,
            conversation_id: None,
            familiar_id: None,
            caller_familiar_id: None,
        };

        let error = SessionRuntime::launch_session(&runtime, &launch).unwrap_err();
        assert!(
            error.to_string().contains("does not support stream-mode"),
            "rejection message should name the constraint, got: {error}"
        );
    }

    #[test]
    fn registration_and_event_writes_take_turns_in_one_runtime() -> Result<()> {
        let home = tempfile::tempdir()?;
        let runtime = LiveSessionRuntime::try_with_coven_home(home.path().to_owned())?;
        let turns = runtime.event_writer.as_ref().unwrap().write_turns();
        let writer = runtime.registration_writer().unwrap();
        let conn = crate::store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        {
            let _turn = writer.turns().for_connection(&conn)?.unwrap();
            assert!(turns.try_enter(std::time::Duration::ZERO).is_none());
        }
        assert!(turns.try_enter(std::time::Duration::ZERO).is_some());
        Ok(())
    }

    #[test]
    fn transport_actions_do_not_hold_the_database_turn() -> Result<()> {
        struct Probe(crate::store::registration::WriteTurns);

        impl Write for Probe {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                assert!(self.0.try_enter(std::time::Duration::ZERO).is_some());
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        impl RuntimeKiller for Probe {
            fn kill(&mut self) -> Result<()> {
                assert!(self.0.try_enter(std::time::Duration::ZERO).is_some());
                Ok(())
            }
        }

        let home = tempfile::tempdir()?;
        let conn = crate::store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        crate::store::insert_session(&conn, &session_record("probe"))?;
        let runtime = LiveSessionRuntime::try_with_coven_home(home.path().to_owned())?;
        let turns = runtime.event_writer.as_ref().unwrap().write_turns();
        runtime.register(
            "probe".into(),
            Box::new(Probe(turns.clone())),
            Box::new(Probe(turns)),
        )?;
        for (path, body) in [
            ("/sessions/probe/input", Some(r#"{"data":"hello"}"#)),
            ("/sessions/probe/kill", None),
        ] {
            let response = crate::api::handle_request_with_runtime(
                "POST",
                path,
                home.path(),
                None,
                body,
                &runtime,
            )?;
            assert_eq!(response.status, 202);
        }
        let kinds: Vec<_> = crate::store::list_events(&conn, "probe")?
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(kinds, ["input", "kill"]);
        Ok(())
    }

    #[test]
    fn live_runtime_reaps_registered_session_on_observed_exit() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        crate::store::insert_session(&conn, &session_record("completed-session"))?;
        drop(conn);

        let runtime = LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf());
        let (observer, registration) =
            runtime.observer_for_session("completed-session".to_string());
        runtime.register_kind_with_registration(
            "completed-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            registration,
        )?;
        let (input, killer) = {
            let sessions = runtime.sessions.lock().unwrap();
            let handle = sessions.get("completed-session").unwrap();
            (
                Arc::downgrade(&handle.input),
                Arc::downgrade(&handle.killer),
            )
        };

        let pty_runner::DetachedPtyObserver { on_exit, .. } = observer;
        on_exit(pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        });

        assert!(!runtime
            .sessions
            .lock()
            .unwrap()
            .contains_key("completed-session"));
        assert!(input.upgrade().is_none(), "child stdin handle was retained");
        assert!(
            killer.upgrade().is_none(),
            "child killer handle was retained"
        );
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        assert_eq!(
            crate::store::get_session(&conn, "completed-session")?
                .unwrap()
                .status,
            "completed"
        );
        Ok(())
    }

    #[test]
    fn live_runtime_does_not_register_session_after_early_observed_exit() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let (observer, registration) = runtime.observer_for_session("fast-session".to_string());
        let pty_runner::DetachedPtyObserver { on_exit, .. } = observer;
        on_exit(pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        });

        runtime.register_kind_with_registration(
            "fast-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            registration,
        )?;

        assert!(!runtime
            .sessions
            .lock()
            .unwrap()
            .contains_key("fast-session"));
        Ok(())
    }

    #[test]
    fn live_runtime_stale_exit_observer_does_not_reap_replacement_registration() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let (stale_observer, stale_registration) =
            runtime.observer_for_session("reused-session".to_string());
        runtime.register_kind_with_registration(
            "reused-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            stale_registration,
        )?;

        let (_replacement_observer, replacement_registration) =
            runtime.observer_for_session("reused-session".to_string());
        runtime.register_kind_with_registration(
            "reused-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            Arc::clone(&replacement_registration),
        )?;

        let pty_runner::DetachedPtyObserver { on_exit, .. } = stale_observer;
        on_exit(pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        });

        let sessions = runtime.sessions.lock().unwrap();
        let handle = sessions.get("reused-session").unwrap();
        assert!(Arc::ptr_eq(&handle.registration, &replacement_registration));
        Ok(())
    }

    #[test]
    fn live_runtime_replacement_drops_old_handle_after_registry_unlock() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let dropped_after_unlock = Arc::new(AtomicBool::new(false));
        runtime.register(
            "reused-session".to_string(),
            Box::new(SharedBuffer::default()),
            Box::new(RegistryLockCheckingKiller {
                sessions: Arc::downgrade(&runtime.sessions),
                dropped_after_unlock: Arc::clone(&dropped_after_unlock),
            }),
        )?;

        runtime.register(
            "reused-session".to_string(),
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
        )?;

        assert!(dropped_after_unlock.load(Ordering::Acquire));
        Ok(())
    }

    #[test]
    fn live_runtime_reaper_recovers_poisoned_registry() -> Result<()> {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let runtime = LiveSessionRuntime::default();
        let (observer, registration) = runtime.observer_for_session("poisoned-session".to_string());
        runtime.register_kind_with_registration(
            "poisoned-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            registration,
        )?;
        let input = {
            let sessions = runtime.sessions.lock().unwrap();
            Arc::downgrade(&sessions.get("poisoned-session").unwrap().input)
        };

        let sessions = Arc::clone(&runtime.sessions);
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _guard = sessions.lock().unwrap();
            panic!("poison live session registry");
        }))
        .is_err());

        let pty_runner::DetachedPtyObserver { on_exit, .. } = observer;
        on_exit(pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        });

        assert!(input.upgrade().is_none(), "child stdin handle was retained");
        let sessions = match runtime.sessions.lock() {
            Ok(_) => panic!("live session registry unexpectedly lost its poison state"),
            Err(poisoned) => poisoned.into_inner(),
        };
        assert!(!sessions.contains_key("poisoned-session"));
        Ok(())
    }

    #[test]
    fn live_runtime_reaper_reports_poison_after_registry_unlock() -> Result<()> {
        use std::panic::{catch_unwind, AssertUnwindSafe};

        let runtime = LiveSessionRuntime::default();
        let registration = Arc::new(LiveSessionRegistration::new(None));
        runtime.register_kind_with_registration(
            "poison-report-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
            Arc::clone(&registration),
        )?;
        let cleanup = LiveSessionExitCleanup {
            session_id: "poison-report-session".to_string(),
            sessions: Arc::downgrade(&runtime.sessions),
            registration,
        };

        let sessions = Arc::clone(&runtime.sessions);
        assert!(catch_unwind(AssertUnwindSafe(|| {
            let _guard = sessions.lock().unwrap();
            panic!("poison live session registry");
        }))
        .is_err());

        let reported_after_unlock = Arc::new(AtomicBool::new(false));
        let reported = Arc::clone(&reported_after_unlock);
        cleanup.mark_exited_with_poison_reporter(|| {
            let registry_is_unlocked = match sessions.try_lock() {
                Ok(_) | Err(std::sync::TryLockError::Poisoned(_)) => true,
                Err(std::sync::TryLockError::WouldBlock) => false,
            };
            reported.store(registry_is_unlocked, Ordering::Release);
        });

        assert!(
            reported_after_unlock.load(Ordering::Acquire),
            "poison diagnostic ran while the live session registry was locked"
        );
        Ok(())
    }

    #[test]
    fn live_runtime_writes_input_to_registered_session() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let output = SharedBuffer::default();
        runtime.register(
            "session-1".to_string(),
            Box::new(output.clone()),
            Box::new(RecordingKiller::default()),
        )?;

        SessionRuntime::send_input(
            &runtime,
            "session-1",
            &serde_json::json!({ "data": "hello live pty" }),
        )?;

        assert_eq!(output.text(), "hello live pty");
        Ok(())
    }

    #[test]
    fn live_runtime_kills_and_removes_registered_session() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let killed = std::sync::Arc::new(std::sync::Mutex::new(false));
        runtime.register(
            "session-1".to_string(),
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller {
                killed: killed.clone(),
            }),
        )?;

        SessionRuntime::kill_session(&runtime, "session-1")?;

        assert!(*killed.lock().unwrap());
        assert!(SessionRuntime::kill_session(&runtime, "session-1")
            .unwrap_err()
            .to_string()
            .contains("not live"));
        Ok(())
    }

    #[test]
    fn runtime_shutdown_kills_all_handles_and_refuses_new_registrations() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let first = Arc::new(Mutex::new(false));
        let second = Arc::new(Mutex::new(false));
        for (id, killed) in [
            ("first", Arc::clone(&first)),
            ("second", Arc::clone(&second)),
        ] {
            runtime.register(
                id.to_string(),
                Box::new(SharedBuffer::default()),
                Box::new(RecordingKiller { killed }),
            )?;
        }

        runtime.shutdown_all()?;

        assert!(*first.lock().unwrap());
        assert!(*second.lock().unwrap());
        let late_killed = Arc::new(Mutex::new(false));
        let late = runtime
            .register(
                "late".to_string(),
                Box::new(SharedBuffer::default()),
                Box::new(RecordingKiller {
                    killed: Arc::clone(&late_killed),
                }),
            )
            .expect_err("shutdown must close admission");
        assert!(late.to_string().contains("shutting down"), "{late:#}");
        assert!(
            *late_killed.lock().unwrap(),
            "pre-lock shutdown rejection must explicitly invoke the supplied PTY killer"
        );
        Ok(())
    }

    #[test]
    fn post_lock_shutdown_rejection_kills_without_holding_registry_lock() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        runtime.shutting_down.store(true, Ordering::Release);
        let killed = Arc::new(Mutex::new(false));
        let registry_was_unlocked = Arc::new(Mutex::new(false));
        let error = runtime
            .register_kind_after_initial_shutdown_check(
                "late-after-check".to_string(),
                LiveSessionKind::Pty,
                Box::new(SharedBuffer::default()),
                Box::new(RegistryObservingKiller {
                    sessions: Arc::downgrade(&runtime.sessions),
                    killed: Arc::clone(&killed),
                    registry_was_unlocked: Arc::clone(&registry_was_unlocked),
                    fail_message: None,
                }),
                Arc::new(LiveSessionRegistration::new(None)),
            )
            .expect_err("shutdown observed under the registry lock must reject admission");

        assert!(error.to_string().contains("shutting down"), "{error:#}");
        assert!(*killed.lock().unwrap());
        assert!(
            *registry_was_unlocked.lock().unwrap(),
            "late-registration cleanup ran while holding the registry lock"
        );
        assert!(runtime.sessions.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn late_registration_reports_shutdown_and_cleanup_failure() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        runtime.shutting_down.store(true, Ordering::Release);
        let error = runtime
            .register(
                "late-cleanup-failure".to_string(),
                Box::new(SharedBuffer::default()),
                Box::new(FailingKiller("synthetic cleanup failure")),
            )
            .expect_err("late registration must fail closed when cleanup also fails");
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("shutting down"), "{diagnostic}");
        assert!(
            diagnostic.contains("failed to terminate the rejected session process tree"),
            "{diagnostic}"
        );
        assert!(
            diagnostic.contains("synthetic cleanup failure"),
            "{diagnostic}"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn daemon_shutdown_descendant_fixture(
        build_dir: &Path,
        pid_file: &Path,
    ) -> pty_runner::HarnessCommand {
        pty_runner::HarnessCommand::fixture(
            "/bin/sh",
            vec![
                "-c".to_string(),
                "sleep 120 </dev/null >/dev/null 2>&1 & echo $! > \"$1\"; wait".to_string(),
                "daemon-shutdown-descendant".to_string(),
                pid_file.to_string_lossy().into_owned(),
            ],
            build_dir.to_path_buf(),
        )
    }

    #[cfg(windows)]
    fn daemon_shutdown_descendant_fixture(
        build_dir: &Path,
        pid_file: &Path,
    ) -> pty_runner::HarnessCommand {
        let probe = pty_runner::windows_console_probe_command(build_dir)
            .expect("compile native Windows process probe");
        pty_runner::HarnessCommand::fixture(
            probe.program().to_string(),
            vec![
                "--spawn-descendant".to_string(),
                pid_file.to_string_lossy().into_owned(),
            ],
            probe.cwd().to_path_buf(),
        )
    }

    #[cfg(any(unix, windows))]
    fn await_daemon_shutdown_descendant_pid(pid_file: &Path) -> Result<u32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(raw) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    return Ok(pid);
                }
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "piped fixture did not publish its descendant pid"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn await_daemon_shutdown_descendant_exit(pid: u32, context: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "{context} left descendant {pid} running"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(windows)]
    fn await_daemon_shutdown_descendant_exit(pid: u32, context: &str) -> Result<()> {
        anyhow::ensure!(
            wait_for_windows_process_exit(pid, Duration::from_secs(10)),
            "{context} left descendant {pid} running"
        );
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn dropping_runtime_terminates_registered_piped_process_tree() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let pid_file = temp_dir.path().join("descendant.pid");
        let command = daemon_shutdown_descendant_fixture(temp_dir.path(), &pid_file);
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let observer = pty_runner::DetachedPtyObserver {
            on_output: Box::new(|_| {}),
            on_exit: Box::new(move |result| {
                let _ = exit_tx.send(result);
            }),
        };
        let piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
        let descendant_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        struct ObservedKiller {
            inner: Box<dyn RuntimeKiller>,
            observations: Arc<Mutex<Vec<String>>>,
        }
        impl RuntimeKiller for ObservedKiller {
            fn kill(&mut self) -> Result<()> {
                self.inner.kill()
            }

            fn signal_shutdown(&mut self) -> Result<()> {
                let started = Instant::now();
                let result = self.inner.signal_shutdown();
                self.observations.lock().unwrap().push(format!(
                    "signal: elapsed_us={}, result={result:?}",
                    started.elapsed().as_micros()
                ));
                result
            }

            fn wait_for_shutdown_quiescence(&mut self, timeout: Duration) -> Result<()> {
                let started = Instant::now();
                let result = self.inner.wait_for_shutdown_quiescence(timeout);
                self.observations.lock().unwrap().push(format!(
                    "quiescence: budget_us={}, elapsed_us={}, result={result:?}",
                    timeout.as_micros(),
                    started.elapsed().as_micros()
                ));
                result
            }

            fn process_group(&self) -> Option<u32> {
                self.inner.process_group()
            }
        }
        let observations = Arc::new(Mutex::new(Vec::new()));
        let runtime = LiveSessionRuntime::default();
        piped.activate(|input, process_tree| {
            runtime.register(
                "piped".to_string(),
                input,
                Box::new(ObservedKiller {
                    inner: Box::new(process_tree),
                    observations: Arc::clone(&observations),
                }),
            )
        })?;

        drop(runtime);
        // Capture the immediate callback assertion before observing descendants.
        // Even on failure, retain whether native containment actually completed.
        let callback_result = exit_rx.try_recv();
        let descendant_result =
            await_daemon_shutdown_descendant_exit(descendant_pid, "runtime drop");
        let result = callback_result.with_context(|| {
                format!(
                    "runtime drop returned before the piped exit callback completed; shutdown observations: {:?}; descendant result: {descendant_result:?}",
                    observations.lock().unwrap()
                )
            })?;
        assert_eq!(result.status, "failed", "{result:?}");
        descendant_result?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn shutdown_admission_failure_drops_already_spawned_piped_process_tree() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let pid_file = temp_dir.path().join("descendant.pid");
        let mut command = daemon_shutdown_descendant_fixture(temp_dir.path(), &pid_file);
        command.set_stdin_prompt_for_test(vec![b'x'; 1024 * 1024]);
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let observer = pty_runner::DetachedPtyObserver {
            on_output: Box::new(|_| {}),
            on_exit: Box::new(move |result| {
                let _ = exit_tx.send(result);
            }),
        };
        let piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
        let descendant_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        let runtime = LiveSessionRuntime::default();
        runtime.shutdown_all()?;

        let error = piped
            .activate(|input, process_tree| {
                runtime.register("late-piped".to_string(), input, Box::new(process_tree))
            })
            .expect_err("shutdown admission must reject a late spawned tree");
        assert!(error.to_string().contains("shutting down"), "{error:#}");
        let result = exit_rx.recv_timeout(Duration::from_secs(10))?;
        assert_eq!(result.status, "failed", "{result:?}");
        await_daemon_shutdown_descendant_exit(descendant_pid, "rejected registration")?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn runtime_kill_interrupts_in_flight_piped_prompt_within_stop_budget() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let pid_file = temp_dir.path().join("never-read.pid");
        let command = pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "never-read",
            &pid_file.to_string_lossy(),
            None,
            vec![b'x'; 1024 * 1024],
        )?;
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let observer = pty_runner::DetachedPtyObserver {
            on_output: Box::new(|_| {}),
            on_exit: Box::new(move |result| {
                let _ = exit_tx.send(result);
            }),
        };
        let mut piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
        let (writing_tx, writing_rx) = std::sync::mpsc::channel();
        piped.notify_prompt_write_started_for_test(writing_tx)?;
        let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        let runtime = Arc::new(LiveSessionRuntime::default());
        let activation_runtime = Arc::clone(&runtime);
        let (activation_tx, activation_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = piped.activate(|input, process_tree| {
                activation_runtime.register(
                    "blocked-prompt".to_string(),
                    input,
                    Box::new(process_tree),
                )
            });
            let _ = activation_tx.send(result);
        });
        // Registration precedes prompt delivery inside `activate`, so the
        // writer's entry event is the readiness signal; a registry poll on a
        // clock was redundant and could only lose under load.
        receive_prompt_delivery_phase(
            &writing_rx,
            "prompt writer entry before kill",
            PROMPT_DELIVERY_HANG_GUARD,
        )?;
        anyhow::ensure!(
            runtime
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key("blocked-prompt"),
            "prompt delivery started before the piped session was registered"
        );

        let started = Instant::now();
        SessionRuntime::kill_session(runtime.as_ref(), "blocked-prompt")?;
        let kill_elapsed = started.elapsed();
        assert!(
            kill_elapsed < Duration::from_secs(2),
            "kill_session returned after {kill_elapsed:?}; the stop budget is two seconds"
        );
        let activation = activation_rx.recv_timeout(PROMPT_DELIVERY_HANG_GUARD)?;
        let error = activation.expect_err("cancellation must interrupt prompt delivery");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("terminated") || diagnostic.contains("failed writing"),
            "{diagnostic}"
        );
        let exit = exit_rx.recv_timeout(PROMPT_DELIVERY_HANG_GUARD)?;
        assert_eq!(exit.status, "failed", "{exit:?}");
        await_daemon_shutdown_descendant_exit(child_pid, "prompt cancellation")?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    fn assert_adopted_publication_precedes_blocked_delivery(stream: bool) -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let session_id = if stream {
            "adopted-blocked-stream"
        } else {
            "adopted-blocked-piped"
        };
        let mut row = session_record(session_id);
        row.status = "created".to_string();
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        crate::store::insert_session(&conn, &row)?;
        drop(conn);

        let pid_file = temp_dir.path().join(if stream {
            "blocked-stream.pid"
        } else {
            "blocked-piped.pid"
        });
        let command = if stream {
            daemon_shutdown_descendant_fixture(temp_dir.path(), &pid_file)
        } else {
            pty_runner::piped_prompt_probe_command(
                temp_dir.path(),
                "never-read",
                &pid_file.to_string_lossy(),
                None,
                vec![b'x'; 4 * 1024 * 1024],
            )?
        };
        let launch = crate::api::SessionLaunch {
            stream_text: false,
            id: session_id.to_string(),
            project_root: temp_dir.path().to_string_lossy().into_owned(),
            cwd: temp_dir.path().to_string_lossy().into_owned(),
            harness: if stream { "claude" } else { "codex" }.to_string(),
            model: None,
            launch_mode: if stream {
                crate::harness::HarnessLaunchMode::Stream
            } else {
                crate::harness::HarnessLaunchMode::NonInteractive
            },
            launch_policy: None,
            prompt: if stream {
                "x".repeat(4 * 1024 * 1024)
            } else {
                "piped prompt is carried by the prepared command".to_string()
            },
            title: "blocked adopted ownership publication".to_string(),
            conversation: None,
            conversation_id: None,
            familiar_id: None,
            caller_familiar_id: None,
        };
        let runtime = Arc::new(LiveSessionRuntime::with_coven_home(
            temp_dir.path().to_path_buf(),
        ));
        let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let callback_count = Arc::clone(&callbacks);
        let callback_home = temp_dir.path().to_path_buf();
        let callback_id = session_id.to_string();
        let (published_tx, published_rx) = std::sync::mpsc::channel();
        let launch_runtime = Arc::clone(&runtime);
        let (launch_tx, launch_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut publish_running = || -> Result<()> {
                callback_count.fetch_add(1, Ordering::SeqCst);
                let conn = crate::store::open_store(&callback_home.join(crate::STORE_FILE_NAME))?;
                let changed = crate::store::update_session_status_if_current(
                    &conn,
                    &callback_id,
                    "created",
                    "running",
                    None,
                    &UtcTime::now().rfc3339_offset(),
                )?;
                anyhow::ensure!(changed, "created row did not publish running");
                let _ = published_tx.send(());
                Ok(())
            };
            let result = launch_runtime.launch_prepared_session(
                &launch,
                None,
                command,
                Some(&mut publish_running),
                false,
                false,
            );
            let _ = launch_tx.send(result);
        });

        let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        published_rx.recv_timeout(Duration::from_secs(2))?;
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        assert_eq!(
            crate::store::get_session(&conn, session_id)?
                .context("blocked adopted session")?
                .status,
            "running"
        );
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
        std::thread::sleep(Duration::from_millis(100));
        assert!(matches!(
            launch_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        let kill = crate::api::handle_request_with_runtime(
            "POST",
            &format!("/sessions/{session_id}/kill"),
            temp_dir.path(),
            None,
            None,
            runtime.as_ref(),
        )?;
        assert_eq!(kill.status, 202, "{}", kill.body);
        let launch_error = launch_rx
            .recv_timeout(Duration::from_secs(2))?
            .expect_err("kill must interrupt blocked initial delivery");
        assert!(
            !launch_error.to_string().is_empty(),
            "blocked launch returned an empty cancellation error"
        );
        assert_eq!(callbacks.load(Ordering::SeqCst), 1);
        assert_eq!(
            crate::store::get_session(&conn, session_id)?
                .context("killed adopted session")?
                .status,
            "killed"
        );
        await_daemon_shutdown_descendant_exit(
            child_pid,
            if stream {
                "blocked adopted stream cancellation"
            } else {
                "blocked adopted piped cancellation"
            },
        )?;
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn adopted_stream_registration_publishes_running_before_blocked_prompt_and_is_killable(
    ) -> Result<()> {
        assert_adopted_publication_precedes_blocked_delivery(true)
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn adopted_piped_registration_publishes_running_before_blocked_prompt_and_is_killable(
    ) -> Result<()> {
        assert_adopted_publication_precedes_blocked_delivery(false)
    }

    #[test]
    fn daemon_harness_receives_maintenance_participant_without_debug_disclosure() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let gate =
            crate::maintenance_gate::MaintenanceGate::at_for_test(temp_dir.path().to_path_buf());
        let writer = gate.acquire_writer("daemon-session", "session")?;
        let expected_capability = writer.participant_capability()?;
        let mut command =
            pty_runner::HarnessCommand::fixture("echo", Vec::new(), temp_dir.path().to_path_buf());

        LiveSessionRuntime::apply_writer_participant(&mut command, Some(&writer))?;

        assert_eq!(
            command.environment_override_for_test(
                crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV
            ),
            Some(expected_capability.as_str())
        );
        assert!(!format!("{command:?}").contains(expected_capability.as_str()));
        assert!(!format!("{:?}", command.cwd()).contains(expected_capability.as_str()));
        Ok(())
    }

    #[test]
    fn daemon_harness_skips_maintenance_participant_without_writer() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let mut command =
            pty_runner::HarnessCommand::fixture("echo", Vec::new(), temp_dir.path().to_path_buf());

        LiveSessionRuntime::apply_writer_participant(&mut command, None)?;

        assert_eq!(
            command.environment_override_for_test(
                crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV
            ),
            None
        );
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn concurrent_api_kill_during_prompt_delivery_preserves_killed_status() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let project_root = temp_dir.path().join("project");
        std::fs::create_dir_all(&project_root)?;
        let pid_file = temp_dir.path().join("api-cancel-never-read.pid");
        let command = pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "never-read",
            &pid_file.to_string_lossy(),
            None,
            vec![b'x'; 1024 * 1024],
        )?;
        let (launched_tx, launched_rx) = std::sync::mpsc::channel();
        let (writing_tx, writing_rx) = std::sync::mpsc::channel();
        let runtime = Arc::new(PromptCancellationApiRuntime {
            inner: LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf()),
            command: Mutex::new(Some(command)),
            launched: Mutex::new(Some(launched_tx)),
            prompt_write_started: Mutex::new(Some(writing_tx)),
            await_root_exit_before_activate: None,
        });
        let body = serde_json::json!({
            "projectRoot": project_root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "prompt": "cancel this blocked delivery"
        })
        .to_string();
        let launch_runtime = Arc::clone(&runtime);
        let launch_home = temp_dir.path().to_path_buf();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let response = crate::api::handle_request_with_runtime(
                "POST",
                "/sessions",
                &launch_home,
                None,
                Some(&body),
                launch_runtime.as_ref(),
            );
            let _ = response_tx.send(response);
        });

        let session_id = receive_prompt_launch_notification(
            &launched_rx,
            &response_rx,
            PROMPT_DELIVERY_HANG_GUARD,
        )?;
        let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        // `activate` registers the session before it starts prompt delivery,
        // so the writer's entry event already proves registration; polling
        // the registry against a clock only added a race to lose.
        receive_prompt_delivery_phase(
            &writing_rx,
            "prompt writer entry before kill",
            PROMPT_DELIVERY_HANG_GUARD,
        )?;
        anyhow::ensure!(
            runtime
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains_key(&session_id),
            "prompt delivery for {session_id} started before the API launch registered it"
        );

        let kill = crate::api::handle_request_with_runtime(
            "POST",
            &format!("/sessions/{session_id}/kill"),
            temp_dir.path(),
            None,
            None,
            runtime.as_ref(),
        )?;
        assert_eq!(kill.status, 202, "{}", kill.body);
        let launch = receive_prompt_delivery_phase(
            &response_rx,
            "launch response after kill",
            PROMPT_DELIVERY_HANG_GUARD,
        )?
        .context("API launch returned an error after concurrent kill")?;
        assert_eq!(launch.status, 500, "{}", launch.body);
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        let row = crate::store::get_session(&conn, &session_id)?
            .context("cancelled API launch row remains present")?;
        assert_eq!(row.status, "killed");
        await_daemon_shutdown_descendant_exit(child_pid, "concurrent API cancellation")?;
        Ok(())
    }

    // Setup and result delivery may wait for a contended CI scheduler. This
    // hang guard is deliberately separate from the strict two-second kill budget.
    const PROMPT_DELIVERY_HANG_GUARD: Duration = Duration::from_secs(30);

    fn receive_prompt_delivery_phase<T>(
        receiver: &std::sync::mpsc::Receiver<T>,
        phase: &str,
        timeout: Duration,
    ) -> Result<T> {
        let started = Instant::now();
        receiver.recv_timeout(timeout).with_context(|| {
            format!(
                "{phase}: elapsed={:?}, budget={timeout:?}",
                started.elapsed()
            )
        })
    }

    fn receive_prompt_launch_notification(
        notification: &std::sync::mpsc::Receiver<String>,
        response: &std::sync::mpsc::Receiver<Result<crate::api::ApiResponse>>,
        timeout: Duration,
    ) -> Result<String> {
        receive_prompt_delivery_phase(notification, "runtime launch notification", timeout)
            .with_context(|| {
                let early_response = match response.try_recv() {
                    Ok(Ok(response)) => format!("HTTP {}: {}", response.status, response.body),
                    Ok(Err(error)) => format!("API error: {error:#}"),
                    Err(std::sync::mpsc::TryRecvError::Empty) => "still pending".to_owned(),
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        "channel disconnected without a response".to_owned()
                    }
                };
                format!("early launch response: {early_response}")
            })
    }

    #[test]
    fn prompt_delivery_phase_timeout_identifies_phase_and_elapsed() {
        let (_sender, receiver) = std::sync::mpsc::channel::<()>();
        let error =
            receive_prompt_delivery_phase(&receiver, "launch response after kill", Duration::ZERO)
                .expect_err("an empty channel must report the awaited phase");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("launch response after kill"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("elapsed="), "{diagnostic}");
        assert!(
            diagnostic.contains("timed out waiting on channel"),
            "{diagnostic}"
        );
    }

    #[test]
    fn prompt_delivery_notification_timeout_reports_early_response() {
        let (_launched, notification) = std::sync::mpsc::channel::<String>();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        response_tx
            .send(Ok(crate::api::ApiResponse {
                status: 500,
                content_type: "application/json",
                body: r#"{"error":"fixture launch failed"}"#.to_owned(),
            }))
            .unwrap();
        let error = receive_prompt_launch_notification(&notification, &response_rx, Duration::ZERO)
            .expect_err("missing launch notification must include the early response");
        let diagnostic = format!("{error:#}");
        assert!(
            diagnostic.contains("runtime launch notification"),
            "{diagnostic}"
        );
        assert!(diagnostic.contains("elapsed="), "{diagnostic}");
        assert!(diagnostic.contains("HTTP 500"), "{diagnostic}");
        assert!(diagnostic.contains("fixture launch failed"), "{diagnostic}");
    }

    #[test]
    fn prompt_delivery_notification_timeout_reports_early_error() {
        let (_launched, notification) = std::sync::mpsc::channel::<String>();
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        response_tx
            .send(Err(anyhow::anyhow!("fixture admission failed")))
            .unwrap();
        let error = receive_prompt_launch_notification(&notification, &response_rx, Duration::ZERO)
            .expect_err("missing launch notification must include an early API error");
        assert!(format!("{error:#}").contains("fixture admission failed"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn api_prompt_delivery_failure_wins_over_successful_root_exit() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let project_root = temp_dir.path().join("project");
        std::fs::create_dir_all(&project_root)?;
        let pid_file = temp_dir.path().join("api-exit-zero-closed-stdin.pid");
        let command = pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "exit-zero-close-stdin",
            &pid_file.to_string_lossy(),
            None,
            vec![b'x'; 1024 * 1024],
        )?;
        let (launched_tx, launched_rx) = std::sync::mpsc::channel();
        let runtime = PromptCancellationApiRuntime {
            inner: LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf()),
            command: Mutex::new(Some(command)),
            launched: Mutex::new(Some(launched_tx)),
            prompt_write_started: Mutex::new(None),
            await_root_exit_before_activate: Some(pid_file.clone()),
        };
        let body = serde_json::json!({
            "projectRoot": project_root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "prompt": "this prompt is replaced by the pipe-capacity fixture payload"
        })
        .to_string();

        let response = crate::api::handle_request_with_runtime(
            "POST",
            "/sessions",
            temp_dir.path(),
            None,
            Some(&body),
            &runtime,
        )?;
        assert_eq!(response.status, 500, "{}", response.body);
        assert!(response.body.contains("launch_failed"), "{}", response.body);
        let session_id = launched_rx.recv_timeout(Duration::from_secs(2))?;
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        let deadline = Instant::now() + Duration::from_secs(3);
        let (row, exit_payload) = loop {
            let row = crate::store::get_session(&conn, &session_id)?
                .context("failed API launch row remains present")?;
            let exit_payload = crate::store::list_events(&conn, &session_id)?
                .into_iter()
                .find(|event| event.kind == "exit")
                .map(|event| event.payload_json);
            if let Some(exit_payload) = exit_payload {
                break (row, exit_payload);
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "failed API launch never persisted its exit event"
            );
            std::thread::sleep(Duration::from_millis(20));
        };

        assert_eq!(row.status, "failed", "{row:?}");
        let exit_payload: Value = serde_json::from_str(&exit_payload)?;
        assert_eq!(exit_payload["status"], "failed", "{exit_payload}");
        assert_eq!(exit_payload["exitCode"], 0, "{exit_payload}");
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn piped_kill_returns_only_after_descendant_output_is_quiescent() -> Result<()> {
        use std::sync::atomic::AtomicUsize;

        let temp_dir = tempfile::tempdir()?;
        let pid_file = temp_dir.path().join("output-descendant.pid");
        // With a marker, the fixture publishes the descendant pid only after
        // the descendant has written to both inherited pipes, so waiting for
        // the pid file waits for output readiness rather than for a clock.
        let ready_marker = temp_dir.path().join("output-descendant.ready");
        let command = pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "descendant-output",
            &pid_file.to_string_lossy(),
            Some(&ready_marker),
            Vec::new(),
        )?;
        let observed = Arc::new(AtomicUsize::new(0));
        let observer_count = Arc::clone(&observed);
        let (output_tx, output_rx) = std::sync::mpsc::sync_channel(1);
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let observer = pty_runner::DetachedPtyObserver {
            on_output: Box::new(move |chunk| {
                observer_count.fetch_add(chunk.len(), Ordering::AcqRel);
                let _ = output_tx.try_send(());
            }),
            on_exit: Box::new(move |result| {
                let _ = exit_tx.send(result);
            }),
        };
        let piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
        let descendant_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        let runtime = LiveSessionRuntime::default();
        piped.activate(|input, process_tree| {
            runtime.register(
                "output-descendant".to_string(),
                input,
                Box::new(process_tree),
            )
        })?;

        // The bytes were already in the pipes when the pid file appeared;
        // this only waits for the parent-side drain thread to hand them to
        // the observer. Hang guard, not a promptness claim.
        receive_prompt_delivery_phase(
            &output_rx,
            "descendant output observer readiness",
            PROMPT_DELIVERY_HANG_GUARD,
        )?;

        let started = Instant::now();
        SessionRuntime::kill_session(&runtime, "output-descendant")?;
        let kill_elapsed = started.elapsed();
        assert!(
            kill_elapsed < Duration::from_secs(2),
            "kill_session returned after {kill_elapsed:?}; the stop budget is two seconds"
        );
        let count_at_return = observed.load(Ordering::Acquire);
        // on_exit follows joining both pipe drains, so no producer can append
        // output after this receipt. A sleep cannot prove that final sequence.
        receive_prompt_delivery_phase(
            &exit_rx,
            "pipe drains completed after kill",
            PROMPT_DELIVERY_HANG_GUARD,
        )?;
        assert_eq!(
            observed.load(Ordering::Acquire),
            count_at_return,
            "descendant output was observed after cancellation returned"
        );
        await_daemon_shutdown_descendant_exit(descendant_pid, "quiescent cancellation")?;

        let already_gone = SessionRuntime::kill_session(&runtime, "output-descendant")
            .expect_err("a completed cancellation must be idempotently not-live");
        assert!(already_gone.downcast_ref::<NotLiveError>().is_some());
        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn shutdown_bounds_pre_registration_launch_and_kills_its_exact_tree() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let pid_file = temp_dir.path().join("pre-registration.pid");
        let command = pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "never-read",
            &pid_file.to_string_lossy(),
            None,
            vec![b'x'; 1024 * 1024],
        )?;
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let observer = pty_runner::DetachedPtyObserver {
            on_output: Box::new(|_| {}),
            on_exit: Box::new(move |result| {
                let _ = exit_tx.send(result);
            }),
        };
        let runtime = Arc::new(LiveSessionRuntime::default());
        let admission = runtime.begin_launch()?;
        let (piped, _provisional_killer) = admission.spawn_owned(|publish| {
            let piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
            let killer: Box<dyn RuntimeKiller> = Box::new(piped.cancellation_handle());
            publish(killer)?;
            Ok(piped)
        })?;
        let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
        let activation_runtime = Arc::clone(&runtime);
        let (at_registration_tx, at_registration_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let (activation_tx, activation_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = piped.activate(|input, process_tree| {
                let _ = at_registration_tx.send(());
                let _ = continue_rx.recv();
                let registered = activation_runtime.register(
                    "pre-registration".to_string(),
                    input,
                    Box::new(process_tree),
                );
                admission.release();
                registered
            });
            let _ = activation_tx.send(result);
        });
        at_registration_rx.recv_timeout(Duration::from_secs(2))?;

        let shutdown_runtime = Arc::clone(&runtime);
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = shutdown_tx.send(shutdown_runtime.shutdown_all());
        });
        shutdown_rx.recv_timeout(Duration::from_secs(2))??;
        await_daemon_shutdown_descendant_exit(child_pid, "bounded pre-registration shutdown")?;
        continue_tx.send(())?;
        let activation = activation_rx.recv_timeout(Duration::from_secs(2))?;
        let error = activation.expect_err("closed admission must reject the pending launch");
        assert!(error.to_string().contains("shutting down"), "{error:#}");
        let exit = exit_rx.recv_timeout(Duration::from_secs(2))?;
        assert_eq!(exit.status, "failed", "{exit:?}");
        Ok(())
    }

    #[test]
    fn shutdown_budget_does_not_wait_for_spawn_closure_after_ownership_publication() -> Result<()> {
        let runtime = Arc::new(LiveSessionRuntime::default());
        let admission = runtime.begin_launch()?;
        let killed = Arc::new(Mutex::new(false));
        let (published_tx, published_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let killed_in_spawn = Arc::clone(&killed);
        let spawn_thread = std::thread::spawn(move || {
            admission.spawn_owned(|publish| {
                publish(Box::new(RecordingKiller {
                    killed: killed_in_spawn,
                }))?;
                let _ = published_tx.send(());
                let _ = continue_rx.recv();
                Ok(())
            })
        });
        published_rx.recv_timeout(Duration::from_secs(1))?;

        let started = Instant::now();
        runtime.shutdown_all()?;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown exceeded its external stop budget"
        );
        assert!(*killed.lock().unwrap());
        continue_tx.send(())?;
        let _ = spawn_thread.join().expect("spawn closure thread")?;
        Ok(())
    }

    #[test]
    fn shutdown_budget_closes_gate_while_spawn_closure_is_stalled_before_publication() -> Result<()>
    {
        let runtime = Arc::new(LiveSessionRuntime::default());
        let admission = runtime.begin_launch()?;
        let killed = Arc::new(Mutex::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (continue_tx, continue_rx) = std::sync::mpsc::channel();
        let killed_in_spawn = Arc::clone(&killed);
        let spawn_thread = std::thread::spawn(move || {
            admission.spawn_owned(|publish| {
                let _ = entered_tx.send(());
                let _ = continue_rx.recv();
                publish(Box::new(RecordingKiller {
                    killed: killed_in_spawn,
                }))?;
                Ok(())
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(1))?;

        let started = Instant::now();
        runtime.shutdown_all()?;
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "shutdown waited on a pre-publication spawn closure"
        );
        assert!(!*killed.lock().unwrap());

        continue_tx.send(())?;
        let error = match spawn_thread.join().expect("spawn closure thread") {
            Ok(_) => anyhow::bail!("a closed launch gate accepted late ownership publication"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("shutting down"), "{error:#}");
        assert!(
            *killed.lock().unwrap(),
            "late publication did not invoke the exact supplied killer"
        );
        Ok(())
    }

    #[derive(Clone, Default)]
    struct SharedBuffer {
        data: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl SharedBuffer {
        fn text(&self) -> String {
            String::from_utf8(self.data.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.data.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct RecordingKiller {
        killed: std::sync::Arc<std::sync::Mutex<bool>>,
    }

    impl RuntimeKiller for RecordingKiller {
        fn kill(&mut self) -> Result<()> {
            *self.killed.lock().unwrap() = true;
            Ok(())
        }
    }

    struct RegistryObservingKiller {
        sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
        killed: Arc<Mutex<bool>>,
        registry_was_unlocked: Arc<Mutex<bool>>,
        fail_message: Option<&'static str>,
    }

    impl RuntimeKiller for RegistryObservingKiller {
        fn kill(&mut self) -> Result<()> {
            *self.killed.lock().unwrap() = true;
            let unlocked = self
                .sessions
                .upgrade()
                .is_some_and(|sessions| sessions.try_lock().is_ok());
            *self.registry_was_unlocked.lock().unwrap() = unlocked;
            if let Some(message) = self.fail_message {
                anyhow::bail!(message);
            }
            Ok(())
        }
    }

    struct FailingKiller(&'static str);

    impl RuntimeKiller for FailingKiller {
        fn kill(&mut self) -> Result<()> {
            anyhow::bail!(self.0)
        }
    }

    struct FailingWriter(&'static str);

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, self.0))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn stream_launch_fixture(id: &str, prompt: &str) -> crate::api::SessionLaunch {
        crate::api::SessionLaunch {
            stream_text: false,
            id: id.to_string(),
            project_root: "/private-project-fixture".to_string(),
            cwd: "/private-project-fixture".to_string(),
            harness: "private-harness-fixture".to_string(),
            model: None,
            launch_mode: crate::harness::HarnessLaunchMode::Stream,
            launch_policy: None,
            prompt: prompt.to_string(),
            title: "private-title-fixture".to_string(),
            conversation: None,
            conversation_id: None,
            familiar_id: None,
            caller_familiar_id: None,
        }
    }

    #[test]
    fn agy_edit_turn_accepts_only_the_initial_message() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let writer = SharedBuffer::default();
        let mut launch = stream_launch_fixture("edit", "write notes\nsecond line");
        launch.harness = "agy".into();
        launch.launch_policy = Some(crate::harness::LaunchPolicy::AntigravityEditTurn);
        runtime.register_kind(
            launch.id.clone(),
            LiveSessionKind::EditTurn,
            Box::new(writer.clone()),
            Box::new(RecordingKiller::default()),
        )?;
        let extra = || runtime.send_input("edit", &json!({"data":"another task"}));
        assert!(extra().is_err());
        runtime.deliver_initial_stream_prompt(&launch)?;
        assert!(extra().is_err());
        assert_eq!(writer.text().lines().count(), 1);
        assert_eq!(
            Arc::strong_count(&writer.data),
            1,
            "stdin must close after delivery"
        );
        Ok(())
    }

    #[test]
    fn main_session_startup_cleanup_failure_returns_while_writer_remains_owned() -> Result<()> {
        struct HeldWriter {
            entered: std::sync::mpsc::Sender<()>,
            release: std::sync::mpsc::Receiver<()>,
            returned: std::sync::mpsc::Sender<()>,
        }
        impl Write for HeldWriter {
            fn write(&mut self, _bytes: &[u8]) -> std::io::Result<usize> {
                let _ = self.entered.send(());
                let _ = self.release.recv();
                let _ = self.returned.send(());
                Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "released test writer",
                ))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let runtime = Arc::new(LiveSessionRuntime::default());
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (returned_tx, returned_rx) = std::sync::mpsc::channel();
        let id = "main-retained-blocked-input";
        runtime.register_kind(
            id.to_string(),
            LiveSessionKind::Stream,
            Box::new(HeldWriter {
                entered: entered_tx,
                release: release_rx,
                returned: returned_tx,
            }),
            Box::new(FailingKiller("injected termination failure")),
        )?;
        let worker_runtime = Arc::clone(&runtime);
        let mut launch = stream_launch_fixture(id, "hello");
        launch.harness = "claude".to_string();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = worker_runtime.launch_main_session_observed(
                &launch,
                Duration::from_millis(100),
                || worker_runtime.deliver_initial_stream_prompt(&launch),
            );
            let retained = result.as_ref().err().is_some_and(|error| {
                error
                    .downcast_ref::<RuntimeOwnershipRetainedError>()
                    .is_some()
            });
            let _ = done_tx.send(retained);
        });
        entered_rx.recv_timeout(Duration::from_secs(60))?;
        // Hang guard only: the writer is deterministically held until this
        // test releases it, and the killer deterministically refuses cleanup.
        let result = done_rx.recv_timeout(Duration::from_secs(10));
        let pending = runtime.live_session_accepts_turn(id)?;
        let _ = release_tx.send(());
        returned_rx.recv_timeout(Duration::from_secs(60))?;
        worker.join().expect("startup worker panicked");
        assert!(result.context("failed cleanup kept startup blocked on its writer")?);
        assert_eq!(pending, Some(false));
        assert!(runtime.sessions.lock().unwrap().contains_key(id));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn main_session_startup_deadline_interrupts_blocked_initial_prompt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let runtime = Arc::new(LiveSessionRuntime::default());
        let worker_runtime = Arc::clone(&runtime);
        let mut launch = stream_launch_fixture("blocked-main-startup", &"x".repeat(1024 * 1024));
        launch.harness = "claude".to_string();
        let command = pty_runner::HarnessCommand::fixture(
            "/bin/sh",
            vec!["-c".to_string(), "exec sleep 60".to_string()],
            temp.path().to_path_buf(),
        );
        let (registered_tx, registered_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = worker_runtime.launch_main_session_observed(
                &launch,
                Duration::from_secs(1),
                || {
                    let mut registered = || {
                        let _ = registered_tx.send(());
                        Ok(())
                    };
                    worker_runtime.launch_prepared_session(
                        &launch,
                        None,
                        command,
                        Some(&mut registered),
                        false,
                        false,
                    )
                },
            );
            let _ = done_tx.send(result.map_err(|error| format!("{error:#}")));
        });
        registered_rx.recv_timeout(Duration::from_secs(60))?;
        // Hang guard, not a promptness assertion. The child never reads stdin;
        // the deadline must cancel a real blocked write and report its cause.
        let result = done_rx.recv_timeout(Duration::from_secs(10));
        if result.is_err() {
            let _ = runtime.kill_session("blocked-main-startup");
        }
        worker.join().expect("startup worker panicked");
        let error = result
            .context("startup deadline did not interrupt initial prompt delivery")?
            .expect_err("non-reading harness must time out");
        assert!(error.contains("startup budget"), "{error}");
        assert_eq!(
            runtime.live_session_accepts_turn("blocked-main-startup")?,
            None
        );
        assert!(runtime.main_session_starts.lock().unwrap().is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn main_session_native_records_survive_real_pipe_eof() -> Result<()> {
        use crate::main_session_start::StartupOutcome;
        const NATIVE: &str = "b5c84cac-58cd-44c5-991b-516ff2635ed9";
        for harness in ["claude", "codex"] {
            for stale in [false, true] {
                let temp = tempfile::tempdir()?;
                let runtime = LiveSessionRuntime::default();
                let mut launch = stream_launch_fixture("eof-startup", "hello");
                launch.harness = harness.to_string();
                let output = match (harness, stale) {
                    ("claude", false) => format!("printf '%s' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{NATIVE}\"}}'"),
                    ("claude", true) => "printf '%s' 'No conversation found with session ID: old' >&2".to_string(),
                    (_, false) => format!("printf '%s' 'session id: {NATIVE}' >&2"),
                    (_, true) => "printf '%s' 'no rollout found for thread id old' >&2".to_string(),
                };
                let consume = if harness == "claude" {
                    "read -r line"
                } else {
                    launch.launch_mode = crate::harness::HarnessLaunchMode::NonInteractive;
                    "cat >/dev/null"
                };
                let mut command = pty_runner::HarnessCommand::fixture(
                    "/bin/sh",
                    vec!["-c".into(), format!("{consume}; {output}")],
                    temp.path().to_path_buf(),
                );
                if harness == "codex" {
                    command.set_stdin_prompt_for_test(b"hello".to_vec());
                }
                let outcome = runtime.launch_main_session_observed(
                    &launch,
                    Duration::from_secs(60),
                    || runtime.launch_prepared_session(&launch, None, command, None, false, false),
                )?;
                let expected = if stale {
                    StartupOutcome::Stale
                } else {
                    StartupOutcome::Ready(NATIVE.into())
                };
                assert_eq!(outcome, expected, "{harness}, stale={stale}");
            }
        }
        Ok(())
    }

    #[test]
    fn main_session_delivery_failure_selects_completion_instead_of_pending_poll() {
        use crate::main_session_start::StartupOutcome;
        // Controlled channel contract: its instantaneous poll is empty, but a
        // completion wait observes the eventual stale record. No scheduler race
        // or wall-clock bound can make a nonblocking receive pass this case.
        let result = recover_startup_after_launch_error(
            anyhow::anyhow!("original delivery failure").context(InitialStreamPromptDeliveryFailed),
            || Some(Ok(StartupOutcome::Stale)),
            || None,
        );
        assert_eq!(result.unwrap(), StartupOutcome::Stale);

        let error = recover_startup_after_launch_error(
            anyhow::anyhow!("original admission failure"),
            || panic!("unmarked failures have no observer completion to await"),
            || None,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "original admission failure");
        for completion in [
            Some(Ok(StartupOutcome::Ready("native-id".into()))),
            Some(Err("observer exited without identity")),
            None,
        ] {
            let error = recover_startup_after_launch_error(
                anyhow::anyhow!("original delivery failure")
                    .context(InitialStreamPromptDeliveryFailed),
                || completion,
                || panic!("marked delivery failures must await observation"),
            )
            .unwrap_err();
            assert!(format!("{error:#}").contains("original delivery failure"));
        }
    }

    #[test]
    fn main_session_delivery_failure_drains_delayed_observer_completion() -> Result<()> {
        use crate::main_session_start::StartupOutcome;
        for stale in [false, true] {
            let runtime = Arc::new(LiveSessionRuntime::default());
            let mut launch = stream_launch_fixture("delayed-startup-exit", "hello");
            launch.harness = "claude".into();
            let (failed_tx, failed_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let worker_runtime = Arc::clone(&runtime);
            let worker = std::thread::spawn(move || -> Result<StartupOutcome> {
                let mut exit_worker = None;
                let outcome = worker_runtime.launch_main_session_observed(
                    &launch,
                    Duration::from_secs(60),
                    || {
                        let monitor = worker_runtime
                            .main_session_starts
                            .lock()
                            .unwrap()
                            .get(&launch.id)
                            .unwrap()
                            .clone();
                        let (observer, registration) =
                            worker_runtime.observer_for_session(launch.id.clone());
                        worker_runtime.register_kind_with_registration(
                            launch.id.clone(),
                            LiveSessionKind::Stream,
                            Box::new(Vec::<u8>::new()),
                            Box::new(RecordingKiller::default()),
                            registration,
                        )?;
                        if stale {
                            monitor.status_observer()(
                                pty_runner::PipedOutputSource::Stderr,
                                b"No conversation found with session ID: old",
                            );
                        }
                        let observer = monitor.observe_exit(observer);
                        worker_runtime.kill_session(&launch.id)?;
                        exit_worker = Some(std::thread::spawn(move || {
                            // Explicit release after delivery failure: no sleep or
                            // scheduling deadline chooses the observer ordering.
                            release_rx.recv().unwrap();
                            (observer.on_exit)(pty_runner::PtyRunResult {
                                status: "failed",
                                exit_code: Some(1),
                            });
                        }));
                        failed_tx.send(())?;
                        Err(anyhow::anyhow!("original prompt delivery failure")
                            .context(InitialStreamPromptDeliveryFailed))
                    },
                );
                exit_worker.unwrap().join().expect("exit observer panicked");
                outcome
            });
            // Hang guard only; the channel establishes the failed-delivery phase.
            let ready = failed_rx.recv_timeout(Duration::from_secs(60));
            let _ = release_tx.send(());
            let result = worker.join().expect("startup worker panicked");
            ready?;
            if stale {
                assert_eq!(result?, StartupOutcome::Stale);
            } else {
                let error =
                    result.expect_err("exit without stale evidence must retain delivery error");
                assert!(format!("{error:#}").contains("original prompt delivery failure"));
            }
            assert_eq!(
                runtime.live_session_accepts_turn("delayed-startup-exit")?,
                None
            );
            assert!(runtime.main_session_starts.lock().unwrap().is_empty());
        }
        Ok(())
    }

    #[test]
    fn main_session_unmarked_failure_preserves_admission_error() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let mut launch = stream_launch_fixture("unstarted-main", "hello");
        launch.harness = "claude".into();
        let error = runtime
            .launch_main_session_observed(&launch, Duration::from_secs(60), || {
                Err(anyhow::anyhow!("original admission refusal"))
            })
            .expect_err("an admission refusal must not become startup success");
        assert_eq!(error.to_string(), "original admission refusal");
        assert!(runtime.main_session_starts.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn main_session_delivery_failure_wait_stays_inside_existing_deadline() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let mut launch = stream_launch_fixture("pending-main-exit", "hello");
        launch.harness = "claude".into();
        // Genuine timeout case: the observer channel deliberately never supplies
        // an outcome. Assert the failure class, not wall-clock promptness.
        let error = runtime
            .launch_main_session_observed(&launch, Duration::from_millis(50), || {
                Err(anyhow::anyhow!("original pending delivery error")
                    .context(InitialStreamPromptDeliveryFailed))
            })
            .expect_err("missing observation must exhaust the same startup deadline");
        assert_eq!(
            error.to_string(),
            "harness exceeded main-session startup budget"
        );
        assert!(runtime.main_session_starts.lock().unwrap().is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn main_session_stale_diagnostic_survives_early_stdin_close() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let runtime = LiveSessionRuntime::default();
        // Larger than the pipe buffer: delivery cannot succeed before the child
        // closes its read end. The diagnostic is emitted before that closure.
        let mut launch = stream_launch_fixture("stale-closed-stdin", &"x".repeat(1024 * 1024));
        launch.harness = "claude".to_string();
        let command = pty_runner::HarnessCommand::fixture(
            "/bin/sh",
            vec![
                "-c".into(),
                "printf '%s' 'No conversation found with session ID: old' >&2; exec 0<&-; exit 1"
                    .into(),
            ],
            temp.path().to_path_buf(),
        );
        let outcome =
            runtime.launch_main_session_observed(&launch, Duration::from_secs(60), || {
                runtime.launch_prepared_session(&launch, None, command, None, false, false)
            })?;
        assert_eq!(outcome, crate::main_session_start::StartupOutcome::Stale);
        assert_eq!(runtime.live_session_accepts_turn(&launch.id)?, None);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn main_session_startup_observes_real_pipes_before_process_exit() -> Result<()> {
        use crate::main_session_start::{StartupMonitor, StartupOutcome};
        const NATIVE: &str = "b5c84cac-58cd-44c5-991b-516ff2635ed9";
        for harness in ["claude", "codex"] {
            let temp = tempfile::tempdir()?;
            let runtime = LiveSessionRuntime::default();
            let mut launch = stream_launch_fixture("startup-fixture", "hello");
            launch.harness = harness.to_string();
            let script = if harness == "claude" {
                format!("read -r line; printf '%s\\n' '{{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"{NATIVE}\"}}'")
            } else {
                launch.launch_mode = crate::harness::HarnessLaunchMode::NonInteractive;
                format!("cat >/dev/null; printf 'thread/resume failed is assistant prose\\n'; printf 'session id: {NATIVE}\\n' >&2")
            };
            let mut command = pty_runner::HarnessCommand::fixture(
                "/bin/sh",
                vec!["-c".to_string(), script],
                temp.path().to_path_buf(),
            );
            if harness == "codex" {
                command.set_stdin_prompt_for_test(b"hello".to_vec());
            }
            let (monitor, receiver) = StartupMonitor::new(harness);
            runtime
                .main_session_starts
                .lock()
                .unwrap()
                .insert(launch.id.clone(), monitor);
            runtime.launch_prepared_session(&launch, None, command, None, false, false)?;
            // Hang guard only; native identity is the discriminating assertion.
            let outcome = receiver
                .recv_timeout(Duration::from_secs(60))?
                .map_err(anyhow::Error::msg)?;
            assert_eq!(
                outcome,
                StartupOutcome::Ready(NATIVE.to_string()),
                "{harness}"
            );
            runtime
                .main_session_starts
                .lock()
                .unwrap()
                .remove(&launch.id);
        }
        Ok(())
    }

    #[test]
    fn main_session_idle_requires_results_for_all_submitted_stream_turns() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let (_output, registration) =
            runtime.observer_for_session_with_writer("stream".into(), None);
        let mut observer = registration.stream_status_observer(None);
        runtime.register_kind_with_registration(
            "stream".into(),
            LiveSessionKind::Stream,
            Box::new(Vec::<u8>::new()),
            Box::new(RecordingKiller::default()),
            registration,
        )?;
        assert!(runtime.live_session_is_idle("stream")?);
        runtime.send_input("stream", &json!({"data":"first"}))?;
        runtime.send_input("stream", &json!({"data":"queued turn"}))?;
        assert!(!runtime.live_session_is_idle("stream")?);
        observer(
            pty_runner::PipedOutputSource::Stdout,
            b"{\"type\":\"result\"}\n",
        );
        assert!(!runtime.live_session_is_idle("stream")?);
        observer(pty_runner::PipedOutputSource::Stdout, b"{\"type\":\"res");
        observer(pty_runner::PipedOutputSource::Stderr, b"diagnostic\n");
        assert!(!runtime.live_session_is_idle("stream")?);
        observer(
            pty_runner::PipedOutputSource::Stdout,
            b"ult\",\"is_error\":true}\n",
        );
        assert!(runtime.live_session_is_idle("stream")?);
        assert!(!runtime.live_session_is_idle("absent")?);
        Ok(())
    }

    #[test]
    fn main_session_turn_capability_uses_registered_process_kind() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        assert_eq!(runtime.live_session_accepts_turn("missing")?, None);
        for (id, kind, expected) in [
            ("stream", LiveSessionKind::Stream, true),
            ("edit", LiveSessionKind::EditTurn, false),
            ("one-shot", LiveSessionKind::Pty, false),
        ] {
            runtime.register_kind(
                id.to_string(),
                kind,
                Box::new(Vec::<u8>::new()),
                Box::new(RecordingKiller::default()),
            )?;
            assert_eq!(runtime.live_session_accepts_turn(id)?, Some(expected));
        }
        Ok(())
    }

    #[test]
    fn failed_initial_stream_input_with_failed_cleanup_retains_typed_ownership() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let session_id = "private-retained-session-fixture";
        let prompt = "private-initial-input-fixture";
        let input_error = "private-input-error-fixture";
        let cleanup_error = "private-cleanup-error-fixture";
        runtime.register_kind(
            session_id.to_string(),
            LiveSessionKind::Stream,
            Box::new(FailingWriter(input_error)),
            Box::new(FailingKiller(cleanup_error)),
        )?;

        let error = runtime
            .deliver_initial_stream_prompt(&stream_launch_fixture(session_id, prompt))
            .expect_err("failed cleanup must report retained runtime ownership");

        assert!(
            error
                .downcast_ref::<RuntimeOwnershipRetainedError>()
                .is_some(),
            "returned anyhow error lost its retained-ownership disposition: {error:#}"
        );
        assert!(
            runtime.sessions.lock().unwrap().contains_key(session_id),
            "failed cleanup discarded the live runtime handle"
        );
        let diagnostic = format!("{error:#}");
        for private in [
            session_id,
            prompt,
            input_error,
            cleanup_error,
            "private-harness-fixture",
            "private-project-fixture",
        ] {
            assert!(
                !diagnostic.contains(private),
                "retained-ownership error leaked private fixture data"
            );
        }
        Ok(())
    }

    #[test]
    fn failed_initial_stream_input_with_successful_cleanup_is_definitive() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let session_id = "definitively-cleaned-session";
        let killer = RecordingKiller::default();
        let killed = Arc::clone(&killer.killed);
        runtime.register_kind(
            session_id.to_string(),
            LiveSessionKind::Stream,
            Box::new(FailingWriter("initial input failed")),
            Box::new(killer),
        )?;

        let error = runtime
            .deliver_initial_stream_prompt(&stream_launch_fixture(session_id, "initial input"))
            .expect_err("initial input failure must be returned after cleanup");

        assert!(
            error
                .downcast_ref::<RuntimeOwnershipRetainedError>()
                .is_none(),
            "confirmed cleanup must remain an ordinary launch error"
        );
        assert!(*killed.lock().unwrap(), "cleanup kill was not invoked");
        assert!(
            !runtime.sessions.lock().unwrap().contains_key(session_id),
            "confirmed cleanup left a live registry handle"
        );
        Ok(())
    }

    #[test]
    fn ordinary_piped_error_stays_ordinary_while_registry_callback_is_delayed() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let session_id = "delayed-registry-cleanup";
        runtime.register(
            session_id.to_string(),
            Box::new(std::io::sink()),
            Box::new(RecordingKiller::default()),
        )?;

        let error = runtime
            .classify_piped_activation_result(Err(anyhow::anyhow!(
                "ordinary definitive prompt failure"
            )))
            .expect_err("ordinary prompt failure must survive classification");

        assert!(
            error
                .downcast_ref::<RuntimeOwnershipRetainedError>()
                .is_none(),
            "registry timing overrode the authoritative cleanup disposition: {error:#}"
        );
        assert_eq!(error.to_string(), "ordinary definitive prompt failure");
        assert!(
            runtime.sessions.lock().unwrap().contains_key(session_id),
            "fixture must model an exit callback delayed before registry removal"
        );
        Ok(())
    }

    #[test]
    fn typed_piped_cleanup_disposition_translates_exactly_and_privately() {
        let runtime = LiveSessionRuntime::default();

        let error = runtime
            .classify_piped_activation_result(Err(anyhow::Error::new(
                pty_runner::PipedLaunchCleanupRetainedError,
            )))
            .expect_err("typed piped cleanup failure must translate");

        assert!(
            error
                .downcast_ref::<RuntimeOwnershipRetainedError>()
                .is_some(),
            "typed pty cleanup disposition did not translate exactly: {error:#}"
        );
        assert_eq!(
            error.to_string(),
            "runtime ownership may remain after launch cleanup"
        );
    }

    #[test]
    fn failed_piped_activation_after_definitive_cleanup_is_ordinary() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        let session_id = "definitively-cleaned-piped-session";
        let killer = RecordingKiller::default();
        let killed = Arc::clone(&killer.killed);
        runtime.register(
            session_id.to_string(),
            Box::new(std::io::sink()),
            Box::new(killer),
        )?;
        SessionRuntime::kill_session(&runtime, session_id)?;
        let error = runtime
            .classify_piped_activation_result(Err(anyhow::anyhow!("piped prompt delivery failed")))
            .expect_err("the prompt failure must survive definitive cleanup");

        assert!(
            error
                .downcast_ref::<RuntimeOwnershipRetainedError>()
                .is_none(),
            "confirmed piped cleanup must remain an ordinary launch error"
        );
        assert_eq!(error.to_string(), "piped prompt delivery failed");
        assert!(*killed.lock().unwrap(), "cleanup kill was not invoked");
        assert!(
            !runtime.sessions.lock().unwrap().contains_key(session_id),
            "confirmed piped cleanup left a live registry handle"
        );
        Ok(())
    }

    struct CountingFailingKiller {
        attempts: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl RuntimeKiller for CountingFailingKiller {
        fn kill(&mut self) -> Result<()> {
            self.attempts.fetch_add(1, Ordering::AcqRel);
            anyhow::bail!("quiescence proof timed out")
        }
    }

    #[cfg(any(unix, windows))]
    struct PromptCancellationApiRuntime {
        inner: LiveSessionRuntime,
        command: Mutex<Option<pty_runner::HarnessCommand>>,
        launched: Mutex<Option<std::sync::mpsc::Sender<String>>>,
        prompt_write_started: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        await_root_exit_before_activate: Option<PathBuf>,
    }

    #[cfg(any(unix, windows))]
    impl SessionRuntime for PromptCancellationApiRuntime {
        fn launch_session(&self, launch: &crate::api::SessionLaunch) -> Result<()> {
            if let Some(sender) = self.launched.lock().unwrap().take() {
                let _ = sender.send(launch.id.clone());
            }
            let command = self
                .command
                .lock()
                .unwrap()
                .take()
                .context("prompt-cancellation fixture command was already consumed")?;
            let (observer, registration) = self.inner.observer_for_session(launch.id.clone());
            let mut piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
            if let Some(sender) = self.prompt_write_started.lock().unwrap().take() {
                piped.notify_prompt_write_started_for_test(sender)?;
            }
            if let Some(pid_file) = &self.await_root_exit_before_activate {
                let pid = await_daemon_shutdown_descendant_pid(pid_file)?;
                await_daemon_shutdown_descendant_exit(pid, "successful pre-delivery root exit")?;
            }
            piped.activate(|input, process_tree| {
                self.inner.register_kind_with_registration(
                    launch.id.clone(),
                    LiveSessionKind::Pty,
                    input,
                    Box::new(process_tree),
                    registration,
                )
            })
        }

        fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
            SessionRuntime::send_input(&self.inner, session_id, payload)
        }

        fn kill_session(&self, session_id: &str) -> Result<()> {
            SessionRuntime::kill_session(&self.inner, session_id)
        }

        fn with_session_event_boundary(
            &self,
            session_id: &str,
            kind: &str,
            payload: &Value,
            request_adoption_id: Option<&str>,
            action: &mut dyn FnMut() -> crate::api::SessionEventBoundaryResult,
        ) -> Option<crate::api::SessionEventBoundaryResult> {
            SessionRuntime::with_session_event_boundary(
                &self.inner,
                session_id,
                kind,
                payload,
                request_adoption_id,
                action,
            )
        }

        fn record_session_event(
            &self,
            session_id: &str,
            kind: &str,
            payload: &Value,
        ) -> Option<Result<()>> {
            SessionRuntime::record_session_event(&self.inner, session_id, kind, payload)
        }

        fn can_record_session_event(
            &self,
            session_id: &str,
            kind: &str,
            payload: &Value,
        ) -> Option<Result<bool>> {
            SessionRuntime::can_record_session_event(&self.inner, session_id, kind, payload)
        }

        fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
            SessionRuntime::event_writer_health(&self.inner)
        }
    }

    struct SignalingKiller {
        killed: Arc<(Mutex<bool>, std::sync::Condvar)>,
    }

    impl RuntimeKiller for SignalingKiller {
        fn kill(&mut self) -> Result<()> {
            let (lock, cvar) = &*self.killed;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
            Ok(())
        }
    }

    struct ExitTriggeringKiller {
        on_exit: Option<Box<dyn FnOnce(pty_runner::PtyRunResult) + Send>>,
        started: Arc<(Mutex<bool>, std::sync::Condvar)>,
        exit_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
    }

    impl RuntimeKiller for ExitTriggeringKiller {
        fn kill(&mut self) -> Result<()> {
            let on_exit = self.on_exit.take().expect("exit callback is present");
            let started = Arc::clone(&self.started);
            let handle = std::thread::spawn(move || {
                let (lock, cvar) = &*started;
                *lock.lock().unwrap() = true;
                cvar.notify_all();
                on_exit(pty_runner::PtyRunResult {
                    status: "killed",
                    exit_code: None,
                });
            });
            let (lock, cvar) = &*self.started;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar.wait(guard).unwrap();
            }
            drop(guard);
            std::thread::yield_now();
            *self.exit_thread.lock().unwrap() = Some(handle);
            Ok(())
        }
    }

    struct RegistryLockCheckingKiller {
        sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
        dropped_after_unlock: Arc<AtomicBool>,
    }

    impl RuntimeKiller for RegistryLockCheckingKiller {
        fn kill(&mut self) -> Result<()> {
            Ok(())
        }
    }

    impl Drop for RegistryLockCheckingKiller {
        fn drop(&mut self) {
            let dropped_after_unlock = match self.sessions.upgrade() {
                Some(sessions) => sessions.try_lock().is_ok(),
                None => true,
            };
            self.dropped_after_unlock
                .store(dropped_after_unlock, Ordering::Release);
        }
    }

    /// `Write` impl whose `write` blocks until a kill signal is set.
    /// Used to simulate a stream-mode child that has stopped reading
    /// stdin — we want `kill_session` to succeed even while
    /// `send_input` is mid-write to that exact session.
    #[derive(Clone)]
    struct BlockingWriter {
        entered: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        unblock: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let (entered_lock, entered_cvar) = &*self.entered;
            *entered_lock.lock().unwrap() = true;
            entered_cvar.notify_all();
            let (lock, cvar) = &*self.unblock;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar.wait(guard).unwrap();
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn output_answering_live_input_before_it_commits_is_stored_after_it() {
        // A stream harness answers stdin before the daemon has committed the
        // input event (#1396). This stdin records the answer from inside the
        // write, the moment a real harness's reply can land.
        struct AnsweringStdin(crate::event_writer::EventWriter);
        impl Write for AnsweringStdin {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .record_output("answering", "{\"type\":\"system\"}\n".to_string())
                    .map_err(std::io::Error::other)?;
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let temp_dir = tempfile::tempdir().unwrap();
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME)).unwrap();
        crate::store::insert_session(&conn, &session_record("answering")).unwrap();
        let runtime = LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf());
        let writer = runtime.event_writer.clone().expect("writer-backed runtime");
        runtime
            .register(
                "answering".to_string(),
                Box::new(AnsweringStdin(writer)),
                Box::new(RecordingKiller::default()),
            )
            .unwrap();

        let payload = serde_json::json!({ "data": "hello" });
        let mut action = || {
            SessionRuntime::send_input(&runtime, "answering", &payload)
                .map_err(crate::api::SessionEventBoundaryError::Runtime)
        };
        SessionRuntime::with_session_event_boundary(
            &runtime,
            "answering",
            "input",
            &payload,
            None,
            &mut action,
        )
        .expect("writer-backed runtime handles input boundaries")
        .expect("input is accepted");

        // Hang guard only: the writer commits the released answer
        // asynchronously. The event kinds are the discriminating assertion.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let events = loop {
            let events = crate::store::list_events(&conn, "answering").unwrap();
            if events.len() >= 2 || std::time::Instant::now() >= deadline {
                break events;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(
            events
                .iter()
                .map(|event| event.kind.as_str())
                .collect::<Vec<_>>(),
            ["input", "output"]
        );
    }

    #[test]
    fn kill_session_succeeds_even_while_send_input_is_blocked_on_a_hung_child() {
        use std::sync::{Arc, Condvar, Mutex as StdMutex};
        use std::thread;

        let temp_dir = tempfile::tempdir().unwrap();
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME)).unwrap();
        crate::store::insert_session(&conn, &session_record("wedged-session")).unwrap();
        drop(conn);

        let runtime = Arc::new(LiveSessionRuntime::with_coven_home(
            temp_dir.path().to_path_buf(),
        ));
        let entered = Arc::new((StdMutex::new(false), Condvar::new()));
        let unblock = Arc::new((StdMutex::new(false), Condvar::new()));
        let writer = BlockingWriter {
            entered: Arc::clone(&entered),
            unblock: Arc::clone(&unblock),
        };
        let killed = Arc::new((StdMutex::new(false), Condvar::new()));
        runtime
            .register(
                "wedged-session".to_string(),
                Box::new(writer),
                Box::new(SignalingKiller {
                    killed: Arc::clone(&killed),
                }),
            )
            .unwrap();

        let sender_runtime = Arc::clone(&runtime);
        let sender = thread::spawn(move || {
            let payload = serde_json::json!({ "data": "wedge" });
            let mut action = || {
                SessionRuntime::send_input(&*sender_runtime, "wedged-session", &payload)
                    .map_err(crate::api::SessionEventBoundaryError::Runtime)
            };
            SessionRuntime::with_session_event_boundary(
                &*sender_runtime,
                "wedged-session",
                "input",
                &payload,
                None,
                &mut action,
            )
            .expect("writer-backed runtime handles input boundaries")
        });

        {
            let (lock, cvar) = &*entered;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar.wait(guard).unwrap();
            }
        }

        let killer_runtime = Arc::clone(&runtime);
        let killer = thread::spawn(move || {
            let payload = serde_json::json!({ "status": "killed" });
            let mut action = || {
                SessionRuntime::kill_session(&*killer_runtime, "wedged-session")
                    .map_err(crate::api::SessionEventBoundaryError::Runtime)
            };
            SessionRuntime::with_session_event_boundary(
                &*killer_runtime,
                "wedged-session",
                "kill",
                &payload,
                None,
                &mut action,
            )
            .expect("writer-backed runtime handles kill boundaries")
        });

        {
            let (lock, cvar) = &*killed;
            let mut guard = lock.lock().unwrap();
            while !*guard {
                guard = cvar.wait(guard).unwrap();
            }
        }
        {
            let (lock, cvar) = &*unblock;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
        }
        sender.join().unwrap().unwrap();
        killer.join().unwrap().unwrap();
    }

    #[test]
    fn failed_kill_retains_exact_handle_for_retry() {
        let runtime = LiveSessionRuntime::default();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        runtime
            .register(
                "retry-kill".to_string(),
                Box::new(SharedBuffer::default()),
                Box::new(CountingFailingKiller {
                    attempts: Arc::clone(&attempts),
                }),
            )
            .unwrap();

        for expected_attempts in 1..=2 {
            let error = SessionRuntime::kill_session(&runtime, "retry-kill")
                .expect_err("failing quiescence proof remains retryable");
            assert!(error.to_string().contains("quiescence proof"));
            assert_eq!(attempts.load(Ordering::Acquire), expected_attempts);
            assert!(
                runtime.sessions.lock().unwrap().contains_key("retry-kill"),
                "failed kill discarded the exact ownership handle"
            );
        }
    }

    #[test]
    fn kill_event_commits_before_concurrent_exit() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        crate::store::insert_session(&conn, &session_record("kill-exit-session"))?;
        drop(conn);

        let runtime = LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf());
        let (observer, registration) =
            runtime.observer_for_session("kill-exit-session".to_string());
        let pty_runner::DetachedPtyObserver { on_exit, .. } = observer;
        let started = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let exit_thread = Arc::new(Mutex::new(None));
        runtime.register_kind_with_registration(
            "kill-exit-session".to_string(),
            LiveSessionKind::Pty,
            Box::new(SharedBuffer::default()),
            Box::new(ExitTriggeringKiller {
                on_exit: Some(on_exit),
                started,
                exit_thread: Arc::clone(&exit_thread),
            }),
            registration,
        )?;

        let response = crate::api::handle_request_with_runtime(
            "POST",
            "/sessions/kill-exit-session/kill",
            temp_dir.path(),
            None,
            None,
            &runtime,
        )?;
        assert_eq!(response.status, 202);
        exit_thread
            .lock()
            .unwrap()
            .take()
            .expect("exit thread was started")
            .join()
            .unwrap();

        let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
        let kinds = crate::store::list_events(&conn, "kill-exit-session")?
            .into_iter()
            .map(|event| event.kind)
            .collect::<Vec<_>>();
        assert_eq!(kinds, ["kill", "exit"]);
        Ok(())
    }

    #[test]
    fn http_reason_phrase_names_bad_requests() {
        assert_eq!(http_reason_phrase(400), "Bad Request");
    }

    #[test]
    fn http_reason_phrase_names_audit_capacity_failures() {
        assert_eq!(http_reason_phrase(507), "Insufficient Storage");
    }

    #[test]
    fn http_reason_phrase_names_memory_detail_failures() {
        let phrases = [
            (413, http_reason_phrase(413)),
            (422, http_reason_phrase(422)),
            (503, http_reason_phrase(503)),
        ];

        assert_eq!(
            phrases,
            [
                (413, "Payload Too Large"),
                (422, "Unprocessable Content"),
                (503, "Service Unavailable"),
            ]
        );
        assert!(phrases.iter().all(|(_, phrase)| *phrase != "OK"));
    }

    #[cfg(unix)]
    #[test]
    fn owner_local_ipc_health_advertises_session_launch_policy() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        let runtime = NoopSessionRuntime;
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &runtime,
            None,
            HostGuard::Disabled,
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.contains("\"apiVersion\""), "got: {response}");
        assert!(
            response.contains(r#""sessionLaunchPolicy":true"#),
            "got: {response}"
        );
    }

    #[test]
    fn if_none_match_names_handles_lists_weak_tags_and_wildcards() {
        let etag = json_body_etag("[]");
        assert!(if_none_match_names(&etag, &etag));
        assert!(if_none_match_names(&format!("W/{etag}"), &etag));
        assert!(if_none_match_names(&format!("\"other\", {etag}"), &etag));
        assert!(if_none_match_names("*", &etag));
        assert!(!if_none_match_names("\"stale\"", &etag));
        assert_ne!(json_body_etag("[]"), json_body_etag("[1]"));
    }

    #[test]
    fn conditional_writer_leaves_non_get_and_non_ok_responses_untagged() {
        let ok = crate::api::ApiResponse::json_body(200, "[]".to_string());
        let mut post = Vec::new();
        write_api_response_conditional(&mut post, &ok, "POST", None).expect("write");
        assert!(!String::from_utf8(post).expect("utf8").contains("ETag:"));
        let missing = crate::api::ApiResponse::json_body(404, "{}".to_string());
        let mut get = Vec::new();
        write_api_response_conditional(&mut get, &missing, "GET", Some("*")).expect("write");
        let get = String::from_utf8(get).expect("utf8");
        assert!(get.starts_with("HTTP/1.1 404 Not Found"), "got: {get}");
        assert!(!get.contains("ETag:"), "got: {get}");
    }

    #[cfg(unix)]
    #[test]
    fn sessions_get_carries_an_etag_and_answers_a_matching_tag_with_304() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let runtime = NoopSessionRuntime;
        let send = |request: String| {
            let mut stream = Cursor::new(request.into_bytes());
            let mut output: Vec<u8> = Vec::new();
            handle_http_stream(
                &mut stream,
                &mut output,
                temp.path(),
                None,
                &runtime,
                None,
                HostGuard::Disabled,
            )
            .expect("handle ok");
            String::from_utf8(output).expect("utf8")
        };

        let first = send(
            "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n".to_string(),
        );
        assert!(first.starts_with("HTTP/1.1 200 OK"), "got: {first}");
        let etag = first
            .lines()
            .find_map(|line| line.strip_prefix("ETag: "))
            .expect("a successful JSON GET carries an ETag")
            .to_string();

        let unchanged = send(format!(
            "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
        ));
        assert!(
            unchanged.starts_with("HTTP/1.1 304 Not Modified"),
            "got: {unchanged}"
        );
        assert!(
            unchanged.contains(&format!("ETag: {etag}")),
            "got: {unchanged}"
        );
        assert!(
            unchanged.ends_with("\r\n\r\n"),
            "a 304 carries no body: {unchanged}"
        );
        assert!(
            !unchanged.contains("Content-Length"),
            "a 304 advertises no length: {unchanged}"
        );

        // Repeated If-None-Match lines are one list: the current tag in an
        // earlier line still matches.
        let repeated = send(format!(
            "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nIf-None-Match: \"stale\"\r\nContent-Length: 0\r\n\r\n"
        ));
        assert!(
            repeated.starts_with("HTTP/1.1 304 Not Modified"),
            "got: {repeated}"
        );

        let stale = send(
            "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: \"stale\"\r\nContent-Length: 0\r\n\r\n".to_string(),
        );
        assert!(stale.starts_with("HTTP/1.1 200 OK"), "got: {stale}");
        assert!(stale.contains(&format!("ETag: {etag}")), "got: {stale}");
        assert!(
            stale.ends_with("[]"),
            "a stale tag gets the full body: {stale}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_converts_api_handler_error_to_json_500() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        std::fs::write(temp.path().join("familiars.toml"), "not = [valid")
            .expect("write malformed config");
        let request = b"GET /api/v1/familiars HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        let runtime = NoopSessionRuntime;

        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &runtime,
            None,
            HostGuard::Disabled,
        )
        .expect("handler errors should still write an HTTP response");

        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 500 Internal Server Error"),
            "got: {response}"
        );
        assert!(
            response.contains(r#""code":"internal_error""#),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn chat_context_admission_surface_survives_the_daemon_level_gate() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        // The daemon-level gate classifies the path exactly as the API handler
        // does, so the real admission surface must still be treated as an
        // admission request -- refused for want of trusted authority, not
        // refused as the wrong route. Both the versioned and unversioned
        // spellings normalize to the same route.
        for route in ["/api/v1/sessions", "/sessions"] {
            let temp = tempfile::tempdir().expect("tempdir");
            ensure_private_coven_home(temp.path()).expect("ensure home");
            let runtime = NoopSessionRuntime;
            let intent = crate::chat_context_admission::test_intent(
                temp.path(),
                "hello",
                serde_json::Value::Null,
            );
            let body = serde_json::json!({
                "projectRoot": temp.path(),
                "harness": "codex",
                "familiarId": "fixture",
                "prompt": "hello",
                "contextAdmission": intent,
            })
            .to_string();
            let request = format!(
                "POST {route} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = Cursor::new(request.into_bytes());
            let mut output: Vec<u8> = Vec::new();
            handle_http_stream(
                &mut stream,
                &mut output,
                temp.path(),
                None,
                &runtime,
                None,
                HostGuard::Disabled,
            )
            .expect("handle ok");
            let response = String::from_utf8(output).expect("utf8");
            assert!(
                response.starts_with("HTTP/1.1 503 Service Unavailable"),
                "{route} got: {response}"
            );
            assert!(
                response.contains(r#""code":"chat_context_admission_unavailable""#),
                "{route} got: {response}"
            );
            assert!(
                !response.contains("chat_context_wrong_route"),
                "{route} was refused as the wrong route: {response}"
            );
            assert!(
                response.contains(r#""receiptIssued":false"#),
                "{route} got: {response}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn chat_context_admission_other_mutations_reject_at_daemon_dispatch() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        // `api::tests::chat_context_admission_cannot_be_dropped_by_other_mutations`
        // asserts this through the API handler. Assert it again through the
        // daemon, which is the layer an actual client reaches, so a future
        // early dispatch added for one of these routes cannot quietly skip the
        // gate the way lifecycle and local control did.
        for (method, route) in [
            ("POST", "/api/v1/cast"),
            ("POST", "/api/v1/actions"),
            ("POST", "/api/v1/afs/sessions"),
            ("POST", "/api/v1/hub/jobs"),
            ("PUT", "/api/v1/familiars/fixture/icon"),
            ("PATCH", "/api/v1/sessions/session-1"),
            ("DELETE", "/api/v1/afs/sessions/session-1"),
        ] {
            let temp = tempfile::tempdir().expect("tempdir");
            ensure_private_coven_home(temp.path()).expect("ensure home");
            let runtime = NoopSessionRuntime;
            let intent = crate::chat_context_admission::test_intent(
                temp.path(),
                "hello",
                serde_json::Value::Null,
            );
            let body = serde_json::json!({
                "projectRoot": temp.path(),
                "harness": "codex",
                "familiarId": "fixture",
                "prompt": "hello",
                "contextAdmission": intent,
            })
            .to_string();
            let request = format!(
                "{method} {route} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = Cursor::new(request.into_bytes());
            let mut output: Vec<u8> = Vec::new();
            handle_http_stream(
                &mut stream,
                &mut output,
                temp.path(),
                None,
                &runtime,
                None,
                HostGuard::Disabled,
            )
            .expect("handle ok");
            let response = String::from_utf8(output).expect("utf8");
            assert!(
                response.starts_with("HTTP/1.1 400 Bad Request"),
                "{method} {route} got: {response}"
            );
            assert!(
                response.contains(r#""code":"chat_context_wrong_route""#),
                "{method} {route} got: {response}"
            );
            assert!(
                !crate::api::store_path(temp.path()).exists(),
                "{method} {route} created a store"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn chat_context_admission_cannot_ride_the_restricted_session_route() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        // `POST /sessions/restricted` is resolved by `session_policy` before the
        // body-read gate below it, so it never reaches either the daemon-level
        // gate or the API handler. It stays safe because `RestrictedRequest` is
        // a closed schema: an unknown `contextAdmission` member is refused at
        // deserialization. This pins that reasoning -- if the schema is ever
        // opened, this route needs its own gate.
        for route in ["/api/v1/sessions/restricted", "/sessions/restricted"] {
            let temp = tempfile::tempdir().expect("tempdir");
            ensure_private_coven_home(temp.path()).expect("ensure home");
            let runtime = NoopSessionRuntime;
            let body = serde_json::json!({
                "contract": "coven.session-policy.v1",
                "requestId": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                "invocationId": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb",
                "profile": "workspace-readonly-no-network.v1",
                "expiresAtUnixMs": 1_800_000_000_000i64,
                "launch": {
                    "projectRoot": "/example/project",
                    "cwd": "/example/project",
                    "harness": "codex",
                    "familiarId": "sage",
                    "launchMode": "nonInteractive",
                    "prompt": "Review the supplied material.",
                    "title": "Wand review"
                },
                "contextAdmission": serde_json::Value::Null,
            })
            .to_string();
            let request = format!(
                "POST {route} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut stream = Cursor::new(request.into_bytes());
            let mut output: Vec<u8> = Vec::new();
            handle_http_stream(
                &mut stream,
                &mut output,
                temp.path(),
                None,
                &runtime,
                None,
                HostGuard::Disabled,
            )
            .expect("handle ok");
            let response = String::from_utf8(output).expect("utf8");
            // Refused, and never admitted: no decision, no session, no store.
            assert!(
                response.starts_with("HTTP/1.1 400 Bad Request"),
                "{route} got: {response}"
            );
            assert!(
                !response.contains(r#""decision""#),
                "{route} produced a session-policy decision: {response}"
            );
            assert!(
                !crate::api::store_path(temp.path()).exists(),
                "{route} created a store"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn chat_context_admission_cannot_ride_an_early_internal_dispatch() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        // Mobile local control and lifecycle shutdown are dispatched before the
        // API handler runs, so they must refuse a chat-context intent rather
        // than take effect while carrying one. A malformed intent is refused at
        // parse; a well-formed one is refused for the route it arrived on.
        let well_formed = crate::chat_context_admission::test_intent(
            Path::new("/example/project"),
            "hello",
            serde_json::Value::Null,
        );
        for (label, admission, expected_code) in [
            ("null", serde_json::Value::Null, "chat_context_invalid"),
            ("well-formed", well_formed, "chat_context_wrong_route"),
        ] {
            for path in [
                "/api/v1/internal/mobile/pairings",
                "/api/v1/internal/mobile/connections",
                "/api/v1/internal/lifecycle/shutdown",
            ] {
                let temp = tempfile::tempdir().expect("tempdir");
                ensure_private_coven_home(temp.path()).expect("ensure home");
                let runtime = NoopSessionRuntime;
                let body = serde_json::json!({ "contextAdmission": admission.clone() }).to_string();
                let request = format!(
                    "POST {path} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let mut stream = Cursor::new(request.into_bytes());
                let mut output: Vec<u8> = Vec::new();
                let outcome = handle_http_stream_with_lifecycle(
                    &mut stream,
                    &mut output,
                    temp.path(),
                    None,
                    &runtime,
                    None,
                    HttpStreamPolicy {
                        host_guard: HostGuard::Disabled,
                        lifecycle: LifecycleControl::OwnerLocal,
                        configure_stream: None,
                    },
                )
                .expect("handle ok");
                let response = String::from_utf8(output).expect("utf8");
                assert!(
                    response.starts_with("HTTP/1.1 400 Bad Request"),
                    "{label} {path} got: {response}"
                );
                assert!(
                    response.contains(&format!(r#""code":"{expected_code}""#)),
                    "{label} {path} got: {response}"
                );
                // The daemon must not be held open for a shutdown it refused.
                assert_eq!(outcome, HttpStreamOutcome::Complete, "{label} {path}");
                // A pairing invitation would carry this field.
                assert!(
                    !response.contains("terminal_output"),
                    "{label} {path} created a pairing: {response}"
                );
            }
        }
    }

    #[test]
    fn mobile_connection_observation_is_unavailable_on_tcp_ingress() {
        let home = tempfile::tempdir().unwrap();
        ensure_private_coven_home(home.path()).unwrap();
        let hosts = vec!["localhost".to_string()];
        let request = "POST /api/v1/internal/mobile/connections HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
        let mut input = std::io::Cursor::new(request.as_bytes());
        let mut output = Vec::new();
        handle_http_stream(
            &mut input,
            &mut output,
            home.path(),
            None,
            &crate::api::NoopSessionRuntime,
            None,
            HostGuard::Loopback {
                allowed_hosts: &hosts,
            },
        )
        .unwrap();
        let response = String::from_utf8(output).unwrap();
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(!response.contains("\"transport\""), "{response}");
    }

    #[test]
    fn main_session_events_preserves_transport_and_context_admission() {
        use crate::api::NoopSessionRuntime;
        let home = tempfile::tempdir().unwrap();
        ensure_private_coven_home(home.path()).unwrap();
        for (method, path, headers, body, status, code) in [
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: evil.example\r\n",
                "",
                403,
                "",
            ),
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: localhost\r\nOrigin: https://evil.example\r\n",
                "",
                403,
                "",
            ),
            (
                "GET",
                "/api/v9/main-session/events",
                "Host: localhost\r\n",
                "",
                404,
                "invalid_request",
            ),
            (
                "POST",
                "/api/v1/main-session/events",
                "Host: localhost\r\n",
                "",
                404,
                "not_found",
            ),
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: localhost\r\nLast-Event-ID: -1\r\n",
                "",
                400,
                "invalid_request",
            ),
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: localhost\r\nLast-Event-ID: 1\r\nLast-Event-ID: 2\r\n",
                "",
                400,
                "invalid_request",
            ),
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: localhost\r\n",
                r#"{"contextAdmission":null}"#,
                404,
                "main_session_not_found",
            ),
            (
                "GET",
                "/api/v1/main-session/events",
                "Host: localhost\r\n",
                "",
                404,
                "main_session_not_found",
            ),
            (
                "POST",
                "/api/v1/main-session/events",
                "Host: localhost\r\n",
                r#"{"contextAdmission":null}"#,
                403,
                "chat_context_forbidden",
            ),
        ] {
            let request = format!(
                "{method} {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let mut out = Vec::new();
            handle_http_stream(
                request.as_bytes(),
                &mut out,
                home.path(),
                None,
                &NoopSessionRuntime,
                None,
                HostGuard::Loopback { allowed_hosts: &[] },
            )
            .unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(
                text.starts_with(&format!("HTTP/1.1 {status} ")),
                "{method} {path}: {text}"
            );
            assert!(text.contains(code), "{text}");
            assert!(
                !text.contains("text/event-stream"),
                "admission must precede stream headers"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_rejects_oversize_body() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        // Claim a body larger than the cap; the handler must reject without
        // reading the body, so the bytes don't need to actually be present.
        let request = format!(
            "POST /api/v1/cast HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            MAX_TCP_BODY_BYTES + 1
        );
        let mut stream = Cursor::new(request.into_bytes());
        let mut output: Vec<u8> = Vec::new();
        let runtime = NoopSessionRuntime;
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &runtime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Disabled,
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 413 Payload Too Large"),
            "got: {response}"
        );
        assert!(response.contains("payload_too_large"), "got: {response}");
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_guard_blocks_cross_origin() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:3000\r\nOrigin: http://evil.example\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback { allowed_hosts: &[] },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_guard_blocks_foreign_host() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback { allowed_hosts: &[] },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_allow_host_permits_listed_host_and_origin() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        // A Tailscale-served request: the proxy forwards the tailnet FQDN as both
        // Host and Origin. Neither is loopback, but both are on the allowlist.
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: coven-host.taile46e90.ts.net\r\nOrigin: https://coven-host.taile46e90.ts.net\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback {
                allowed_hosts: &allowed,
            },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_allow_host_blocks_different_origin_port() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: coven-host.taile46e90.ts.net\r\nOrigin: https://coven-host.taile46e90.ts.net:4444\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback {
                allowed_hosts: &allowed,
            },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_allow_host_still_blocks_unlisted_host() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        // Allowlisting one host must not open the guard for a different one.
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback {
                allowed_hosts: &allowed,
            },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn host_allowlist_match_is_case_and_port_insensitive() {
        let allowed = vec!["Coven-Host.Taile46E90.TS.net".to_string()];
        // Host: case-insensitive, and a forwarded port must not defeat the match.
        assert!(host_in_allowlist(
            Some("coven-host.taile46e90.ts.net:3000"),
            &allowed
        ));
        assert!(host_in_allowlist(
            Some("COVEN-HOST.TAILE46E90.TS.NET"),
            &allowed
        ));
        // Non-members and an empty allowlist never match.
        assert!(!host_in_allowlist(Some("evil.example"), &allowed));
        assert!(!host_in_allowlist(
            Some("coven-host.taile46e90.ts.net"),
            &[]
        ));
        assert!(!host_in_allowlist(None, &allowed));
    }

    #[cfg(unix)]
    #[test]
    fn origin_allowlist_requires_exact_https_origin() {
        let allowed = vec!["Coven-Host.Taile46E90.TS.net".to_string()];
        assert!(origin_in_allowlist(
            "https://coven-host.taile46e90.ts.net",
            &allowed
        ));
        assert!(origin_in_allowlist(
            "HTTPS://COVEN-HOST.TAILE46E90.TS.NET",
            &allowed
        ));
        assert!(!origin_in_allowlist(
            "http://coven-host.taile46e90.ts.net",
            &allowed
        ));
        assert!(!origin_in_allowlist(
            "https://coven-host.taile46e90.ts.net:4444",
            &allowed
        ));
        assert!(!origin_in_allowlist("https://evil.example", &allowed));
    }

    #[test]
    fn allowed_origin_entries_with_a_scheme_or_path_never_match() {
        // Each entry would collapse into a bare authority if a trailing slash
        // were stripped before validation; the contract says they never match.
        for entry in [
            "example.com/",
            "https:///",
            "https://example.com/",
            "https://example.com/path",
            "https://example.com",
            "/",
            "",
        ] {
            assert_eq!(
                normalize_allowed_origin(entry),
                None,
                "{entry:?} must not normalize to an allowed origin"
            );
            assert!(
                !origin_in_allowlist("https://example.com", &[entry.to_string()]),
                "{entry:?} must not match https://example.com"
            );
        }
        assert_eq!(
            normalize_allowed_origin(" example.com:8443 ").as_deref(),
            Some("https://example.com:8443")
        );
        // The Origin side is just as strict: a serialized origin has no path.
        assert_eq!(normalize_https_origin("https://example.com/"), None);
        assert_eq!(normalize_https_origin("https:///"), None);
        assert_eq!(
            normalize_https_origin("https://example.com").as_deref(),
            Some("https://example.com")
        );
    }

    #[cfg(unix)]
    #[test]
    fn origin_allowlist_preserves_allowed_port() {
        let allowed = vec!["coven-host.taile46e90.ts.net:8443".to_string()];
        assert!(origin_in_allowlist(
            "https://coven-host.taile46e90.ts.net:8443",
            &allowed
        ));
        assert!(!origin_in_allowlist(
            "https://coven-host.taile46e90.ts.net",
            &allowed
        ));
    }

    #[cfg(unix)]
    #[test]
    fn is_loopback_host_accepts_only_real_loopback_addresses() {
        // Real loopback: the whole 127.0.0.0/8, ::1, and the localhost name.
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("127.0.0.2"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("localhost"));
        // Hostnames that merely *start with* "127." must NOT pass: a DNS-rebinding
        // attacker can register 127.evil.com -> 127.0.0.1 and would otherwise slip
        // through a string-prefix check and defeat the loopback guard.
        assert!(!is_loopback_host("127.evil.com"));
        assert!(!is_loopback_host("127001.example.com"));
        assert!(!is_loopback_host("evil.example"));
        assert!(!is_loopback_host(""));
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_guard_allows_loopback_origin() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: localhost:3000\r\nOrigin: http://localhost:3000\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            Some(MAX_TCP_BODY_BYTES),
            HostGuard::Loopback { allowed_hosts: &[] },
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
    }

    struct PolicyUntouchedRuntime;
    impl SessionRuntime for PolicyUntouchedRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            panic!("denied request launched");
        }
        fn send_input(&self, _: &str, _: &serde_json::Value) -> Result<()> {
            panic!("denied request accessed runtime");
        }
        fn kill_session(&self, _: &str) -> Result<()> {
            panic!("denied request accessed runtime");
        }
        fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
            panic!("policy request inspected runtime health");
        }
    }

    #[test]
    fn session_policy_http_rejects_invalid_utf8_and_oversize_before_effects() {
        for path in [
            "/api/v1/sessions/restricted",
            "/sessions/restricted",
            "/api/v1/sessions/restricted?source=wand",
        ] {
            for guard in [
                HostGuard::Disabled,
                HostGuard::Loopback { allowed_hosts: &[] },
            ] {
                for (length, body) in [(1, &b"\xff"[..]), (1_048_577, &b""[..])] {
                    let temp = tempfile::tempdir().unwrap();
                    let home = temp.path().join("must-not-exist");
                    let mut request = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n").into_bytes();
                    request.extend_from_slice(body);
                    let mut output = Vec::new();
                    handle_http_stream(
                        std::io::Cursor::new(request),
                        &mut output,
                        &home,
                        None,
                        &PolicyUntouchedRuntime,
                        Some(MAX_SOCKET_BODY_BYTES),
                        guard,
                    )
                    .unwrap();
                    assert!(!home.exists(), "denied HTTP request created store/home");
                    let output = String::from_utf8(output).unwrap();
                    let (status, code) = match guard {
                        HostGuard::Disabled => ("HTTP/1.1 400 Bad Request", "invalid_request"),
                        HostGuard::Loopback { .. } => ("HTTP/1.1 403 Forbidden", "forbidden"),
                    };
                    assert!(output.starts_with(status), "{output}");
                    let payload: serde_json::Value =
                        serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1).unwrap();
                    assert_eq!(payload["error"]["code"], code);
                    assert!(payload.get("admission").is_none());
                }
            }
        }
    }

    #[test]
    fn dispatch_http_is_refused_over_tcp_before_its_body_is_read() {
        for path in [
            "/api/v1/dispatched-sessions",
            "/dispatched-sessions",
            "/api/v1/dispatched-sessions?source=cave",
        ] {
            // The declared body never arrives: an answer proves it was not
            // awaited. Over owner-local IPC only an oversize length is
            // refused this early.
            for (guard, length, status, code) in [
                (
                    HostGuard::Loopback { allowed_hosts: &[] },
                    512,
                    "HTTP/1.1 403 Forbidden",
                    "forbidden",
                ),
                (
                    HostGuard::Disabled,
                    1_048_577,
                    "HTTP/1.1 400 Bad Request",
                    "invalid_request",
                ),
            ] {
                let temp = tempfile::tempdir().unwrap();
                let home = temp.path().join("must-not-exist");
                let request = format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n"
                );
                let mut output = Vec::new();
                handle_http_stream(
                    std::io::Cursor::new(request),
                    &mut output,
                    &home,
                    None,
                    &PolicyUntouchedRuntime,
                    Some(MAX_SOCKET_BODY_BYTES),
                    guard,
                )
                .unwrap();
                assert!(!home.exists(), "refused dispatch created store/home");
                let output = String::from_utf8(output).unwrap();
                assert!(output.starts_with(status), "{output}");
                let payload: serde_json::Value =
                    serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(payload["error"]["code"], code);
            }
        }
    }

    #[test]
    fn session_policy_http_preserves_exact_refusal_digest_and_inert_discovery() -> Result<()> {
        let mut value: serde_json::Value = serde_json::from_str(include_str!(
            "../../../spec/coven-session-policy/v1/fixtures/request.json"
        ))?;
        value["expiresAtUnixMs"] = serde_json::json!(UtcTime::now().timestamp_millis() + 300_000);
        value["launch"]["title"] = serde_json::json!("caf\u{e9}");
        let compact = value.to_string();
        let padded = format!(" \n{compact}\n ");
        for body in [&compact, &padded] {
            for guard in [
                HostGuard::Disabled,
                HostGuard::Loopback { allowed_hosts: &[] },
            ] {
                let temp = tempfile::tempdir()?;
                let home = temp.path().join("must-not-exist");
                let request = format!("POST /api/v1/sessions/restricted HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                let mut output = Vec::new();
                handle_http_stream(
                    std::io::Cursor::new(request),
                    &mut output,
                    &home,
                    None,
                    &PolicyUntouchedRuntime,
                    Some(MAX_SOCKET_BODY_BYTES),
                    guard,
                )?;
                assert!(!home.exists());
                let output = String::from_utf8(output)?;
                let payload: serde_json::Value =
                    serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1)?;
                match guard {
                    HostGuard::Disabled => {
                        assert!(output.starts_with("HTTP/1.1 409 Conflict"), "{output}");
                        assert_eq!(payload["admission"], "not_started");
                        assert_eq!(
                            payload["requestDigest"],
                            format!(
                                "sha256:{}",
                                crate::automations::contract::canonical_json::sha256_hex(
                                    body.as_bytes()
                                )
                            )
                        );
                    }
                    HostGuard::Loopback { .. } => {
                        assert!(output.starts_with("HTTP/1.1 403 Forbidden"), "{output}");
                        assert_eq!(payload["error"]["code"], "forbidden");
                    }
                }
            }
        }
        for guard in [
            HostGuard::Disabled,
            HostGuard::Loopback { allowed_hosts: &[] },
        ] {
            let temp = tempfile::tempdir()?;
            let home = temp.path().join("must-not-exist");
            let request = b"GET /api/v1/session-policy HTTP/1.1\r\nHost: localhost\r\n\r\n";
            let mut output = Vec::new();
            handle_http_stream(
                std::io::Cursor::new(request),
                &mut output,
                &home,
                None,
                &PolicyUntouchedRuntime,
                Some(MAX_SOCKET_BODY_BYTES),
                guard,
            )?;
            assert!(!home.exists());
            let output = String::from_utf8(output)?;
            assert!(output.starts_with("HTTP/1.1 200 OK"), "{output}");
            assert_eq!(
                output.split_once("\r\n\r\n").unwrap().1,
                include_str!("../../../spec/coven-session-policy/v1/fixtures/discovery.json")
                    .trim_end_matches('\n')
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn proposal_decision_http_route_preserves_transport_authority() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        for decision in ["approve", "reject"] {
            let proposal_id = uuid::Uuid::new_v4();
            let request = format!(
                "POST /api/v1/threads/proposals/{proposal_id}/{decision} HTTP/1.1\r\n\
                 Host: localhost\r\nContent-Length: 2\r\n\r\n{{}}"
            );

            let tcp_home = tempfile::tempdir().expect("tempdir");
            ensure_private_coven_home(tcp_home.path()).expect("ensure home");
            let mut tcp_stream = Cursor::new(request.as_bytes().to_vec());
            let mut tcp_output = Vec::new();
            handle_http_stream(
                &mut tcp_stream,
                &mut tcp_output,
                tcp_home.path(),
                None,
                &NoopSessionRuntime,
                None,
                HostGuard::Loopback { allowed_hosts: &[] },
            )
            .expect("handle TCP request");
            let tcp_response = String::from_utf8(tcp_output).expect("utf8");
            assert!(
                tcp_response.starts_with("HTTP/1.1 403 Forbidden"),
                "{decision}: {tcp_response}"
            );
            assert!(
                tcp_response.contains(r#""code":"transport_forbidden""#),
                "{decision}: {tcp_response}"
            );
            assert!(!tcp_home.path().join("coven.sqlite3").exists());

            let ipc_home = tempfile::tempdir().expect("tempdir");
            ensure_private_coven_home(ipc_home.path()).expect("ensure home");
            let mut ipc_stream = Cursor::new(request.as_bytes().to_vec());
            let mut ipc_output = Vec::new();
            handle_http_stream(
                &mut ipc_stream,
                &mut ipc_output,
                ipc_home.path(),
                None,
                &NoopSessionRuntime,
                None,
                HostGuard::Disabled,
            )
            .expect("handle owner-local request");
            let ipc_response = String::from_utf8(ipc_output).expect("utf8");
            assert!(
                ipc_response.starts_with("HTTP/1.1 404 Not Found"),
                "{decision}: {ipc_response}"
            );
            assert!(
                ipc_response.contains(r#""why":"proposal-not-found""#),
                "{decision}: {ipc_response}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn proposal_decision_http_route_preserves_typed_no_write_outcome() -> anyhow::Result<()> {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;

        let temp = tempfile::tempdir()?;
        ensure_private_coven_home(temp.path())?;
        let workspace = crate::api::tests::seed_warded_familiar(temp.path())?;
        std::fs::create_dir_all(workspace.join("reviewed"))?;
        std::fs::write(workspace.join("reviewed/skill.md"), "before")?;
        let staged = crate::api::tests::post_edits(
            temp.path(),
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
        )?;
        let staged: serde_json::Value = serde_json::from_str(&staged.body)?;
        let proposal_id = staged["proposalId"]
            .as_str()
            .context("proposal id")?
            .to_string();
        crate::ward::set_conditional_write_hook(
            workspace.canonicalize()?.join("reviewed/skill.md"),
            b"concurrent".to_vec(),
        );
        let request = format!(
            "POST /api/v1/threads/proposals/{proposal_id}/approve HTTP/1.1\r\n\
             Host: local\r\nContent-Length: 2\r\n\r\n{{}}"
        );
        let mut stream = Cursor::new(request.into_bytes());
        let mut output = Vec::new();

        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            None,
            HostGuard::Disabled,
        )?;

        let response = String::from_utf8(output)?;
        assert!(
            response.starts_with("HTTP/1.1 500 Internal Server Error"),
            "{response}"
        );
        assert!(
            response.contains(r#""code":"ward_apply_failed""#),
            "{response}"
        );
        assert!(response.contains(r#""writeApplied":false"#), "{response}");
        assert!(
            !response.contains(r#""code":"internal_error""#),
            "{response}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn handle_http_stream_unix_path_ignores_origin() {
        use crate::api::NoopSessionRuntime;
        use std::io::Cursor;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let request = b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\nOrigin: http://evil.example\r\n\r\n";
        let mut stream = Cursor::new(Vec::from(&request[..]));
        let mut output: Vec<u8> = Vec::new();
        handle_http_stream(
            &mut stream,
            &mut output,
            temp.path(),
            None,
            &NoopSessionRuntime,
            None,
            HostGuard::Disabled,
        )
        .expect("handle ok");
        let response = String::from_utf8(output).expect("utf8");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
    }

    #[cfg(unix)]
    #[test]
    fn tcp_health_does_not_advertise_owner_only_session_launch_policy() {
        use crate::api::NoopSessionRuntime;
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::thread;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let listener = bind_tcp_listener("127.0.0.1:0").expect("bind tcp");
        let addr = listener.local_addr().expect("local addr");
        let coven_home = temp.path().to_path_buf();
        let server = thread::spawn(move || {
            let runtime = NoopSessionRuntime;
            serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[])
                .expect("serve tcp");
        });

        let mut client = TcpStream::connect(addr).expect("connect");
        client
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("read timeout");
        client
            .write_all(
                b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
            )
            .expect("write request");
        let mut response = String::new();
        client.read_to_string(&mut response).expect("read response");
        server.join().expect("server thread");

        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.contains("\"apiVersion\""), "got: {response}");
        assert!(
            response.contains(r#""sessionLaunchPolicy":false"#),
            "got: {response}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn tcp_rejects_launch_policy_before_session_row_or_runtime_launch() -> Result<()> {
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::sync::atomic::AtomicBool;
        use std::thread;

        struct LaunchDetectingRuntime(Arc<AtomicBool>);
        impl SessionRuntime for LaunchDetectingRuntime {
            fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> Result<()> {
                self.0.store(true, Ordering::Release);
                Ok(())
            }

            fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
                Ok(())
            }

            fn kill_session(&self, _session_id: &str) -> Result<()> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir()?;
        ensure_private_coven_home(temp.path())?;
        let project_root = temp.path().join("project");
        std::fs::create_dir_all(&project_root)?;
        let body = serde_json::json!({
            "projectRoot": project_root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "launchPolicy": {
                "approval": "never",
                "sandbox": "workspace-write",
                "addDirs": []
            },
            "prompt": "write artifacts/primary.md"
        })
        .to_string();
        let request = format!(
            "POST /api/v1/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let listener = bind_tcp_listener("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let coven_home = temp.path().to_path_buf();
        let launched = Arc::new(AtomicBool::new(false));
        let launched_for_server = Arc::clone(&launched);
        let server = thread::spawn(move || {
            let runtime = LaunchDetectingRuntime(launched_for_server);
            serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[])
        });

        let mut client = TcpStream::connect(addr)?;
        client.set_read_timeout(Some(Duration::from_secs(5)))?;
        client.write_all(request.as_bytes())?;
        let mut response = String::new();
        client.read_to_string(&mut response)?;
        server.join().expect("server thread")?;

        assert!(
            response.starts_with("HTTP/1.1 403 Forbidden"),
            "got: {response}"
        );
        assert!(response.contains(r#""code":"forbidden""#), "{response}");
        assert!(response.contains("owner-gated local IPC"), "{response}");
        assert!(!launched.load(Ordering::Acquire));
        let conn = crate::store::open_store(&temp.path().join(crate::STORE_FILE_NAME))?;
        assert!(crate::store::list_sessions(&conn)?.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_tcp_listener_serves_memory_overview_over_tcp() -> Result<()> {
        use crate::api::NoopSessionRuntime;
        use std::io::{Read, Write};
        use std::net::TcpStream;
        use std::thread;

        let temp = tempfile::tempdir()?;
        ensure_private_coven_home(temp.path())?;
        let memory_dir = temp.path().join("memory").join("sage");
        std::fs::create_dir_all(&memory_dir)?;
        std::fs::write(memory_dir.join("notes.md"), "Durable fact.")?;
        let listener = bind_tcp_listener("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let coven_home = temp.path().to_path_buf();
        let server = thread::spawn(move || {
            let runtime = NoopSessionRuntime;
            serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[])
        });

        let mut client = TcpStream::connect(addr)?;
        client.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
        client.write_all(
            b"GET /api/v1/memory/overview HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
        )?;
        let mut response = String::new();
        client.read_to_string(&mut response)?;
        server.join().expect("server thread")?;

        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.contains(r#""entries":1"#), "got: {response}");
        assert!(response.contains(r#""detail":true"#), "got: {response}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_tcp_listener_rejects_non_loopback() {
        let error = bind_tcp_listener("0.0.0.0:0").expect_err("should reject wildcard bind");
        let msg = format!("{error:#}");
        assert!(
            msg.contains("non-loopback"),
            "unexpected error message: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_refuses_to_take_over_a_healthy_incumbent() {
        use crate::api::NoopSessionRuntime;
        use std::thread;
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let home = temp.path().to_path_buf();

        // Stand up an incumbent daemon: a bound socket plus a thread that answers
        // a single /health probe, reporting its authenticated peer pid.
        let incumbent = bind_api_socket(&home).expect("bind incumbent");
        let canonical_home = std::fs::canonicalize(&home).expect("canonicalize home");
        let socket = daemon_socket_path(&canonical_home)
            .to_string_lossy()
            .into_owned();
        let server_home = home.clone();
        let status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-06-18T00:00:00Z".to_string(),
            socket,
            process_creation_time: None,
        };
        let server = thread::spawn(move || {
            serve_next_connection(&incumbent, &server_home, Some(status), &NoopSessionRuntime)
                .expect("serve health probe");
        });

        // A second daemon must NOT clobber the live socket. It should bail and
        // name the incumbent pid rather than unlink the inode out from under it.
        let error = bind_api_socket(&home).expect_err("must refuse takeover");
        server.join().expect("incumbent server thread");
        let msg = format!("{error:#}");
        assert!(
            msg.contains("refusing to take over") && msg.contains(&std::process::id().to_string()),
            "unexpected error: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_reclaims_a_dead_socket_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(temp.path()).expect("ensure home");
        let home = temp.path().to_path_buf();

        // A crashed daemon (SIGKILL bypasses Drop) leaves the socket file behind
        // with nothing listening — connecting refuses. Reclaiming it must still
        // succeed, otherwise the guard would wedge every restart.
        let dead = bind_api_socket(&home).expect("first bind");
        drop(dead); // closes the listener; the socket file lingers, unserved
        let reclaimed = bind_api_socket(&home);
        assert!(
            reclaimed.is_ok(),
            "should reclaim a dead socket: {reclaimed:?}"
        );
    }

    #[test]
    fn recovers_persisted_running_sessions_as_orphaned() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut running = session_record("running");
        running.status = "running".to_string();
        let mut killed = session_record("killed");
        killed.status = "killed".to_string();
        crate::store::insert_session(&conn, &running)?;
        crate::store::insert_session(&conn, &killed)?;
        drop(conn);

        let updated = recover_orphaned_sessions(temp_dir.path(), "2026-04-27T08:00:00Z")?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let sessions = crate::store::list_sessions(&conn)?;

        assert_eq!(updated, 1);
        assert_eq!(session_status(&sessions, "running"), "orphaned");
        assert_eq!(session_status(&sessions, "killed"), "killed");
        Ok(())
    }

    /// A live-registry killer whose harness sits in a fixed process group.
    struct GroupedKiller(u32);

    impl RuntimeKiller for GroupedKiller {
        fn kill(&mut self) -> Result<()> {
            Ok(())
        }

        fn process_group(&self) -> Option<u32> {
            Some(self.0)
        }
    }

    fn register_for_liveness(
        runtime: &LiveSessionRuntime,
        id: &str,
        killer: Box<dyn RuntimeKiller>,
    ) -> Result<()> {
        runtime.register(id.to_string(), Box::new(SharedBuffer::default()), killer)
    }

    fn lost_ids(lost: &[LostSession]) -> Vec<&str> {
        lost.iter().map(|session| session.id.as_str()).collect()
    }

    fn statuses(coven_home: &Path) -> Result<Vec<crate::store::SessionRecord>> {
        let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
        crate::store::list_sessions(&conn)
    }

    #[test]
    fn liveness_sweep_orphans_a_session_that_left_the_registry_without_an_exit() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        crate::store::insert_session(&conn, &session_record("lost"))?;
        crate::store::insert_session(&conn, &session_record("live"))?;
        let runtime = LiveSessionRuntime::default();
        register_for_liveness(&runtime, "lost", Box::new(RecordingKiller::default()))?;
        register_for_liveness(&runtime, "live", Box::new(RecordingKiller::default()))?;
        // The exit observer removed the handle, but the exit never persisted.
        runtime.sessions.lock().unwrap().remove("lost");

        let start = Instant::now();
        let probe = |_| true;
        assert!(runtime.lost_sessions(start, probe).is_empty());
        let almost = start + LOST_SESSION_GRACE - Duration::from_secs(1);
        assert!(runtime.lost_sessions(almost, probe).is_empty());
        let lost = runtime.lost_sessions(start + LOST_SESSION_GRACE, probe);
        assert_eq!(lost_ids(&lost), ["lost"]);

        let orphaned = runtime.settle_lost_sessions(&conn, &lost, "2026-10-02T23:00:00Z");
        assert_eq!(orphaned, vec!["lost".to_string()]);
        let sessions = statuses(temp_dir.path())?;
        assert_eq!(session_status(&sessions, "lost"), "orphaned");
        assert_eq!(session_status(&sessions, "live"), "running");
        // Settled sessions are no longer tracked.
        let later = start + LOST_SESSION_GRACE * 3;
        assert!(runtime.lost_sessions(later, probe).is_empty());
        Ok(())
    }

    #[test]
    fn liveness_sweep_orphans_a_registered_session_whose_process_group_is_gone() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        for id in ["stuck", "alive", "ungrouped"] {
            crate::store::insert_session(&conn, &session_record(id))?;
        }
        let runtime = LiveSessionRuntime::default();
        register_for_liveness(&runtime, "stuck", Box::new(GroupedKiller(41)))?;
        register_for_liveness(&runtime, "alive", Box::new(GroupedKiller(42)))?;
        // No process group to probe: only leaving the registry can lose it.
        register_for_liveness(&runtime, "ungrouped", Box::new(RecordingKiller::default()))?;

        let start = Instant::now();
        let probe = |group| group == 42;
        assert!(runtime.lost_sessions(start, probe).is_empty());
        let lost = runtime.lost_sessions(start + LOST_SESSION_GRACE, probe);
        assert_eq!(lost_ids(&lost), ["stuck"]);
        let orphaned = runtime.settle_lost_sessions(&conn, &lost, "2026-10-02T23:00:00Z");
        assert_eq!(orphaned, vec!["stuck".to_string()]);

        let sessions = statuses(temp_dir.path())?;
        assert_eq!(session_status(&sessions, "stuck"), "orphaned");
        assert_eq!(session_status(&sessions, "alive"), "running");
        assert_eq!(session_status(&sessions, "ungrouped"), "running");
        // Its exit observer is stuck, so the sweep releases the handle that
        // observer would have removed. Live sessions keep theirs.
        let sessions = runtime.sessions.lock().unwrap();
        assert!(!sessions.contains_key("stuck"));
        assert!(sessions.contains_key("alive"));
        assert!(sessions.contains_key("ungrouped"));
        Ok(())
    }

    #[test]
    fn liveness_sweep_leaves_settled_external_and_unregistered_rows_alone() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut completed = session_record("completed");
        completed.status = "completed".to_string();
        let mut external = session_record("external");
        external.external = true;
        crate::store::insert_session(&conn, &completed)?;
        crate::store::insert_session(&conn, &external)?;
        // A `coven run` session writes the store directly and never registers
        // with this daemon, so the sweep has no claim on it.
        crate::store::insert_session(&conn, &session_record("cli-run"))?;
        let runtime = LiveSessionRuntime::default();
        register_for_liveness(&runtime, "completed", Box::new(RecordingKiller::default()))?;
        register_for_liveness(&runtime, "external", Box::new(RecordingKiller::default()))?;
        runtime.sessions.lock().unwrap().clear();

        let start = Instant::now();
        assert!(runtime.lost_sessions(start, |_| false).is_empty());
        let lost = runtime.lost_sessions(start + LOST_SESSION_GRACE, |_| false);
        assert_eq!(lost_ids(&lost), ["completed", "external"]);
        let orphaned = runtime.settle_lost_sessions(&conn, &lost, "2026-10-02T23:00:00Z");
        assert!(orphaned.is_empty());

        let sessions = statuses(temp_dir.path())?;
        assert_eq!(session_status(&sessions, "completed"), "completed");
        assert_eq!(session_status(&sessions, "external"), "running");
        assert_eq!(session_status(&sessions, "cli-run"), "running");
        let later = start + LOST_SESSION_GRACE * 3;
        assert!(runtime.lost_sessions(later, |_| false).is_empty());
        Ok(())
    }

    #[test]
    fn liveness_sweep_spares_a_newer_registration_under_the_same_id() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        crate::store::insert_session(&conn, &session_record("resumed"))?;
        let runtime = LiveSessionRuntime::default();
        register_for_liveness(&runtime, "resumed", Box::new(RecordingKiller::default()))?;
        runtime.sessions.lock().unwrap().remove("resumed");

        let start = Instant::now();
        assert!(runtime.lost_sessions(start, |_| true).is_empty());
        let lost = runtime.lost_sessions(start + LOST_SESSION_GRACE, |_| true);
        assert_eq!(lost_ids(&lost), ["resumed"]);
        // A newer registration under the same id lands before the sweep
        // settles the older one.
        register_for_liveness(&runtime, "resumed", Box::new(RecordingKiller::default()))?;
        assert!(runtime
            .settle_lost_sessions(&conn, &lost, "2026-10-02T23:00:00Z")
            .is_empty());

        let sessions = statuses(temp_dir.path())?;
        assert_eq!(session_status(&sessions, "resumed"), "running");
        assert!(runtime.sessions.lock().unwrap().contains_key("resumed"));
        let later = start + LOST_SESSION_GRACE * 3;
        assert!(runtime.lost_sessions(later, |_| true).is_empty());
        Ok(())
    }

    #[test]
    fn liveness_sweep_stands_down_during_shutdown() -> Result<()> {
        let runtime = LiveSessionRuntime::default();
        register_for_liveness(&runtime, "draining", Box::new(RecordingKiller::default()))?;
        runtime.sessions.lock().unwrap().clear();
        runtime.shutting_down.store(true, Ordering::Release);

        let start = Instant::now();
        assert!(runtime.lost_sessions(start, |_| false).is_empty());
        assert!(runtime
            .lost_sessions(start + LOST_SESSION_GRACE * 2, |_| false)
            .is_empty());
        Ok(())
    }

    #[test]
    fn recovers_stale_created_sessions_as_failed() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        // Helper's fixed 2026-04-27 created_at sits far past the TTL → stale.
        let mut stale = session_record("stale-created");
        stale.status = "created".to_string();
        // A row registered "just now" is inside the TTL and must survive —
        // its `coven run` may still be launching.
        let mut fresh = session_record("fresh-created");
        fresh.status = "created".to_string();
        fresh.created_at = crate::api::current_timestamp();
        let mut completed = session_record("completed");
        completed.status = "completed".to_string();
        crate::store::insert_session(&conn, &stale)?;
        crate::store::insert_session(&conn, &fresh)?;
        crate::store::insert_session(&conn, &completed)?;
        drop(conn);

        let updated = recover_stale_created_sessions(temp_dir.path(), "2026-04-27T08:00:00Z")?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let sessions = crate::store::list_sessions(&conn)?;

        assert_eq!(updated, 1);
        assert_eq!(session_status(&sessions, "stale-created"), "failed");
        assert_eq!(session_status(&sessions, "fresh-created"), "created");
        assert_eq!(session_status(&sessions, "completed"), "completed");
        Ok(())
    }

    #[test]
    fn writes_reads_and_clears_daemon_status() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };

        write_status(temp_dir.path(), &status)?;

        assert_eq!(read_status(temp_dir.path())?, Some(status));
        assert!(clear_status(temp_dir.path())?);
        assert_eq!(read_status(temp_dir.path())?, None);
        assert!(!clear_status(temp_dir.path())?);
        Ok(())
    }

    fn windows_status_fixture(process_creation_time: Option<&str>) -> String {
        let mut status = serde_json::json!({
            "pid": 12345,
            "startedAt": "2026-04-27T10:00:00Z",
            "socket": "coven-daemon-v1-fixture.sock",
        });
        if let Some(process_creation_time) = process_creation_time {
            status["processCreationTime"] =
                serde_json::Value::String(process_creation_time.to_owned());
        }
        status.to_string()
    }

    #[test]
    fn windows_status_creation_time_matches_the_same_live_process() -> Result<()> {
        let creation_time = 134_157_822_123_456_789_u64;
        let status =
            parse_daemon_status(&windows_status_fixture(Some(&creation_time.to_string())))?;

        assert_eq!(
            recorded_windows_process_state(&status, Some(creation_time)),
            RecordedProcessState::Matching
        );
        Ok(())
    }

    #[test]
    fn windows_status_creation_time_detects_a_reused_pid() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(Some("134157822123456789")))?;

        assert_eq!(
            recorded_windows_process_state(&status, Some(134_157_822_999_999_999)),
            RecordedProcessState::Mismatched
        );
        Ok(())
    }

    #[test]
    fn legacy_windows_status_without_creation_time_remains_unverifiable() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(None))?;

        assert_eq!(
            recorded_windows_process_state(&status, Some(134_157_822_123_456_789)),
            RecordedProcessState::Unverifiable
        );
        assert_eq!(
            recorded_windows_process_state(&status, None),
            RecordedProcessState::Gone
        );
        Ok(())
    }

    #[test]
    fn malformed_windows_status_creation_time_fails_closed() {
        for malformed in [
            serde_json::Value::Null,
            serde_json::json!(134_157_822_123_456_789_u64),
            serde_json::json!(""),
            serde_json::json!("0"),
            serde_json::json!("-1"),
            serde_json::json!("not-a-filetime"),
            serde_json::json!("18446744073709551616"),
        ] {
            let mut status: serde_json::Value =
                serde_json::from_str(&windows_status_fixture(None)).unwrap();
            status["processCreationTime"] = malformed.clone();

            let error = parse_daemon_status(&status.to_string())
                .expect_err("malformed process creation time must be rejected");
            assert!(
                error
                    .to_string()
                    .contains("invalid Windows process creation time"),
                "unexpected error for {malformed}: {error:#}"
            );
        }
    }

    #[test]
    fn windows_process_creation_time_serializes_without_losing_filetime_width() -> Result<()> {
        let status = parse_daemon_status(&windows_status_fixture(Some(&u64::MAX.to_string())))?;

        let serialized = serde_json::to_value(&status)?;
        assert_eq!(
            serialized["processCreationTime"],
            serde_json::Value::String(u64::MAX.to_string())
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn reads_stale_windows_status_without_a_live_pipe() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: windows_pipe_name(temp_dir.path())?,
            process_creation_time: None,
        };

        write_status(temp_dir.path(), &status)?;

        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn stop_clears_stale_windows_status_without_a_live_pipe() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: windows_pipe_name(temp_dir.path())?,
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        assert!(stop_background_server_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: false,
                signal_error: Some("No such process".to_string()),
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
        )?);

        assert_eq!(read_status(temp_dir.path())?, None);
        Ok(())
    }

    #[cfg(windows)]
    fn inherited_legacy_windows_status(
        coven_home: &Path,
        pid: u32,
        socket: Option<String>,
    ) -> Result<DaemonStatus> {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let socket = socket.unwrap_or_else(|| {
            let mut hasher = DefaultHasher::new();
            coven_home.to_string_lossy().hash(&mut hasher);
            format!("coven-daemon-{:016x}.sock", hasher.finish())
        });
        let status = DaemonStatus {
            pid,
            started_at: "2026-04-27T10:00:00Z".to_owned(),
            socket,
            process_creation_time: None,
        };
        write_inherited_windows_status(coven_home, serde_json::to_vec(&status)?)?;
        Ok(status)
    }

    #[cfg(windows)]
    #[test]
    fn lifecycle_clears_inherited_legacy_status_only_after_pid_is_dead() -> Result<()> {
        use coven_client::DaemonEndpoint;

        let temp_dir = tempfile::tempdir()?;
        let mut exited = Command::new("cmd.exe").args(["/C", "exit", "0"]).spawn()?;
        let exited_pid = exited.id();
        assert!(exited.wait()?.success());
        let status = inherited_legacy_windows_status(temp_dir.path(), exited_pid, None)?;
        assert!(
            DaemonEndpoint::discover(temp_dir.path()).is_err(),
            "endpoint discovery must reject an unavailable legacy pipe"
        );

        let state = background_server_status(temp_dir.path())?;

        assert_eq!(state, None);
        assert!(!daemon_status_path(temp_dir.path()).exists());
        assert_ne!(status.socket, windows_pipe_name(temp_dir.path())?);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn lifecycle_preserves_inherited_legacy_status_while_pid_is_alive() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = inherited_legacy_windows_status(temp_dir.path(), std::process::id(), None)?;

        let state = background_server_status(temp_dir.path())?;
        assert_eq!(state, Some(DaemonStatusState::Stale(status.clone())));
        ensure_background_server(
            temp_dir.path(),
            Path::new("coven.exe"),
            "2026-04-27T11:00:00Z".to_owned(),
        )
        .expect_err("start must not replace an unavailable legacy record with a live PID");
        stop_background_server(temp_dir.path())
            .expect_err("stop must not signal or clear an unverified live PID");
        restart_background_server(
            temp_dir.path(),
            Path::new("coven.exe"),
            "2026-04-27T11:00:00Z".to_owned(),
        )
        .expect_err("restart must not signal or clear an unverified live PID");

        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn lifecycle_rejects_redirected_inherited_legacy_status_without_clearing() -> Result<()> {
        use std::hash::{DefaultHasher, Hash, Hasher};

        let temp_dir = tempfile::tempdir()?;
        let other_home = temp_dir.path().join("other-profile");
        let mut hasher = DefaultHasher::new();
        other_home.to_string_lossy().hash(&mut hasher);
        let other_profile = format!("coven-daemon-{:016x}.sock", hasher.finish());

        for socket in [other_profile, "other-daemon.sock".to_owned()] {
            inherited_legacy_windows_status(temp_dir.path(), 12345, Some(socket))?;
            let result = background_server_status(temp_dir.path());
            assert!(result.is_err());
            assert!(
                daemon_status_path(temp_dir.path()).exists(),
                "rejected status must not be cleared"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn check_owned_by_current_user_refuses_foreign_ownership() {
        let path = std::path::Path::new("/tmp/coven-example");
        // Owned by the current effective uid: accepted.
        assert!(check_owned_by_current_user(path, 1000, 1000).is_ok());
        // Owned by another uid (e.g. a root-planted dir while we run as a normal
        // user): refused before we ever touch it.
        let err = check_owned_by_current_user(path, 0, 1000)
            .expect_err("a foreign-owned path must be refused");
        assert!(
            err.to_string().contains("owned by uid 0"),
            "error should name the foreign owner, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_status_and_socket_use_owner_only_permissions() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o755))?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };

        write_status(temp_dir.path(), &status)?;
        let status_mode = std::fs::metadata(daemon_status_path(temp_dir.path()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(status_mode, 0o600);

        let listener = bind_api_socket(temp_dir.path())?;
        assert!(daemon_socket_path(temp_dir.path()).exists());
        let socket_mode = std::fs::metadata(daemon_socket_path(temp_dir.path()))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(socket_mode, 0o600);
        drop(listener);

        let home_mode = std::fs::metadata(temp_dir.path())?.permissions().mode() & 0o777;
        assert_eq!(home_mode, 0o700);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn daemon_socket_path_stays_inside_coven_home() {
        // AUTH.md L134: the socket must resolve directly inside COVEN_HOME, so
        // bind_api_socket's containment guard always holds for the derived path.
        let home = std::path::Path::new("/some/coven/home");
        assert_eq!(daemon_socket_path(home).parent(), Some(home));
    }

    #[test]
    fn daemon_startup_status_socket_uses_unix_socket_for_unix_platform() -> Result<()> {
        let home = Path::new("/tmp/coven-home");
        assert_eq!(
            daemon_startup_status_socket_for_platform(home, DaemonIpcPlatform::Unix)?,
            daemon_socket_path(home).to_string_lossy()
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn daemon_startup_status_socket_uses_named_pipe_for_windows_platform() -> Result<()> {
        let home = Path::new(env!("CARGO_MANIFEST_DIR"));
        let socket = daemon_startup_status_socket_for_platform(home, DaemonIpcPlatform::Windows)?;

        assert_eq!(
            socket,
            coven_client::owner_only_windows_pipe_name(home).map_err(anyhow::Error::new)?
        );
        assert!(socket.starts_with("coven-daemon-"), "socket={socket}");
        assert!(socket.ends_with(".sock"), "socket={socket}");
        assert_ne!(socket, daemon_socket_path(home).to_string_lossy());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_publishes_private_listener_atomically() -> Result<()> {
        let home = tempfile::tempdir()?;
        let listener = bind_api_socket_with_publisher(home.path(), |staged, target| {
            assert!(!target.exists());
            let metadata = std::fs::symlink_metadata(staged)?;
            assert!(metadata.file_type().is_socket());
            assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
            assert!(staged.file_name().unwrap().len() <= target.file_name().unwrap().len());
            std::fs::hard_link(staged, target)
        })?;
        let client = UnixStream::connect(daemon_socket_path(home.path()))?;
        let (server, _) = listener.accept()?;
        assert_eq!(std::fs::read_dir(home.path())?.count(), 1);
        drop((client, server, listener));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_never_clobbers_a_raced_publication_target() -> Result<()> {
        let home = tempfile::tempdir()?;
        let result = bind_api_socket_with_publisher(home.path(), |staged, target| {
            std::fs::write(target, b"unrelated raced file")?;
            std::fs::hard_link(staged, target)
        });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(daemon_socket_path(home.path()))?,
            b"unrelated raced file"
        );
        assert_eq!(std::fs::read_dir(home.path())?.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_hardens_coven_home_permissions() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o755))?;

        let listener = bind_api_socket(temp_dir.path())?;
        drop(listener);

        let home_mode = std::fs::metadata(temp_dir.path())?.permissions().mode() & 0o777;
        assert_eq!(home_mode, 0o700);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ensure_private_coven_home_rejects_symlinked_home() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp_dir = tempfile::tempdir()?;
        let target = temp_dir.path().join("real-home");
        std::fs::create_dir(&target)?;
        let link = temp_dir.path().join("link-home");
        symlink(&target, &link)?;

        let error = ensure_private_coven_home(&link)
            .expect_err("a symlinked Coven home must be refused (AUTH.md fail-closed)");
        assert!(
            error.to_string().contains("symlink"),
            "error should name the symlink cause, got: {error}"
        );
        assert!(error.to_string().contains("COVEN_HOME"));
        assert!(error.to_string().contains("coven doctor"));
        assert_eq!(std::fs::read_link(link)?, target);
        assert!(std::fs::read_dir(target)?.next().is_none());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn ensure_private_coven_home_preserves_access_to_existing_children() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let existing_dir = temp_dir.path().join("repo");
        let existing_file = existing_dir.join("existing.txt");
        std::fs::create_dir(&existing_dir)?;
        std::fs::write(&existing_file, "before")?;

        ensure_private_coven_home(temp_dir.path())?;

        assert!(existing_dir.is_dir());
        std::fs::write(&existing_file, "after")?;
        assert_eq!(std::fs::read_to_string(&existing_file)?, "after");
        std::fs::write(temp_dir.path().join("new.txt"), "new")?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_refuses_symlinked_socket_path() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp_dir = tempfile::tempdir()?;
        // Plant a symlink (to a real file) where the socket should be created.
        let decoy = temp_dir.path().join("decoy");
        std::fs::write(&decoy, b"x")?;
        symlink(&decoy, daemon_socket_path(temp_dir.path()))?;

        let error = bind_api_socket(temp_dir.path())
            .expect_err("a symlinked socket path must be refused (AUTH.md fail-closed)");
        assert!(
            error.to_string().contains("symlink"),
            "error should name the symlink cause, got: {error}"
        );
        // The guard must refuse before touching the link, so its target survives.
        assert!(
            decoy.exists(),
            "the symlink target must not be removed by the bind guard"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn bind_api_socket_refuses_non_socket_at_socket_path() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::write(daemon_socket_path(temp_dir.path()), b"not a socket")?;

        let error = bind_api_socket(temp_dir.path()).expect_err(
            "a non-socket file at the socket path must be refused (AUTH.md fail-closed)",
        );
        assert!(
            error.to_string().contains("not a socket"),
            "error should name the non-socket cause, got: {error}"
        );
        Ok(())
    }

    #[test]
    fn read_status_still_errors_on_corrupt_daemon_status() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(temp_dir.path())?;
        write_test_daemon_status_text(temp_dir.path(), "{not json\n")?;

        let error = read_status(temp_dir.path()).expect_err("read_status should remain strict");

        assert!(error.to_string().contains("failed to parse daemon status"));
        assert!(
            daemon_status_path(temp_dir.path()).exists(),
            "strict read should not clear corrupt metadata"
        );
        Ok(())
    }

    #[test]
    fn read_status_rejects_oversized_metadata_without_parsing_or_removing_it() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status_path = daemon_status_path(temp_dir.path());
        write_test_daemon_status_text(
            temp_dir.path(),
            &" ".repeat(coven_client::MAX_DAEMON_STATUS_BYTES + 1),
        )?;

        let error = read_status(temp_dir.path()).expect_err("oversized daemon status must fail");

        assert!(
            error
                .to_string()
                .contains("daemon status exceeded the 16384-byte limit"),
            "unexpected error: {error:#}"
        );
        assert!(
            status_path.exists(),
            "an oversized status must be preserved"
        );
        Ok(())
    }

    #[test]
    fn background_server_status_clears_corrupt_metadata_without_daemon() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        std::fs::create_dir_all(temp_dir.path())?;
        write_test_daemon_status_text(temp_dir.path(), "{not json\n")?;

        let state = background_server_status_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
        )?;

        assert_eq!(state, None);
        assert!(
            !daemon_status_path(temp_dir.path()).exists(),
            "status command path should clear corrupt daemon metadata"
        );
        Ok(())
    }

    #[test]
    fn malformed_process_creation_time_is_repaired_only_from_authenticated_health() -> Result<()> {
        struct AuthenticatedRecoveryController {
            recovered: Option<DaemonStatus>,
        }

        impl DaemonStopController for AuthenticatedRecoveryController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                panic!("status recovery must not stop a daemon")
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                Ok(RecordedProcessState::Gone)
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                Ok(self.recovered.as_ref() == Some(status))
            }

            fn status_from_default_socket(
                &self,
                _coven_home: &Path,
                _deadline: LifecycleDeadline,
            ) -> Result<Option<DaemonStatus>> {
                Ok(self.recovered.clone())
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let socket = test_daemon_status_socket(temp_dir.path());
        let malformed = serde_json::json!({
            "pid": 12345,
            "startedAt": "2026-08-16T15:30:00Z",
            "socket": socket,
            "processCreationTime": "not-a-filetime",
        });
        write_test_daemon_status_text(temp_dir.path(), &malformed.to_string())?;

        let unavailable = background_server_status_locked_with_controller(
            temp_dir.path(),
            &AuthenticatedRecoveryController { recovered: None },
        );
        let refusal = unavailable
            .err()
            .context("malformed identity without authenticated health must fail closed")?;
        // The refusal must be the preserved parse error. An exhausted
        // lifecycle deadline is also an error, and a bare `is_err` could not
        // tell the two apart when this case failed on a loaded runner.
        assert!(
            is_daemon_status_parse_error(&refusal),
            "malformed identity must be refused for its parse error, got: {refusal:#}"
        );
        assert!(
            daemon_status_path(temp_dir.path()).exists(),
            "malformed identity must be preserved while it cannot be securely resolved"
        );

        let recovered = DaemonStatus {
            pid: 54321,
            started_at: "2026-08-16T15:31:00Z".to_owned(),
            socket,
            process_creation_time: Some(WindowsProcessCreationTime::new(134_157_822_123_456_789)?),
        };
        let state = background_server_status_locked_with_controller(
            temp_dir.path(),
            &AuthenticatedRecoveryController {
                recovered: Some(recovered.clone()),
            },
        )?;
        assert_eq!(state, Some(DaemonStatusState::Running(recovered.clone())));
        assert_eq!(read_status(temp_dir.path())?, Some(recovered));
        Ok(())
    }

    #[test]
    fn stop_background_server_keeps_status_when_existing_daemon_survives() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        let error = stop_background_server_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: true,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: true,
                signaled: std::sync::Arc::default(),
            },
        )
        .expect_err("stop should refuse to clear status while pid is alive");

        assert!(error.to_string().contains("did not exit"));
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[test]
    fn stop_background_server_clears_stale_status_when_pid_is_gone() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        assert!(stop_background_server_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: false,
                signal_error: Some("No such process".to_string()),
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
        )?);

        assert_eq!(read_status(temp_dir.path())?, None);
        Ok(())
    }

    #[test]
    fn stop_background_server_refuses_unverified_live_pid_without_signaling() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;
        let controller = FakeStopController {
            pid_alive: true,
            exited_after_signal: true,
            signal_error: None,
            verified_daemon: false,
            signaled: std::sync::Arc::default(),
        };

        let error = stop_background_server_with_controller(temp_dir.path(), &controller)
            .expect_err("stop should not signal an unverified live pid");

        assert!(error.to_string().contains("could not be verified"));
        assert_eq!(*controller.signaled.lock().unwrap(), 0);
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[test]
    fn stop_uses_one_verified_process_identity_for_signal_and_wait() -> Result<()> {
        struct BoundIdentityController {
            stop_calls: std::sync::Arc<std::sync::Mutex<usize>>,
        }

        impl DaemonStopController for BoundIdentityController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                *self.stop_calls.lock().unwrap() += 1;
                Ok(VerifiedStopOutcome::Exited)
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                panic!("verified stop must not reopen a process by PID")
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                panic!("verified stop must bind health and process identity in one operation")
            }
        }

        let temp_dir = tempfile::tempdir()?;
        write_status(
            temp_dir.path(),
            &DaemonStatus {
                pid: 12345,
                started_at: "2026-04-27T10:00:00Z".to_owned(),
                socket: test_daemon_status_socket(temp_dir.path()),
                process_creation_time: None,
            },
        )?;
        let stop_calls = std::sync::Arc::new(std::sync::Mutex::new(0));

        assert!(stop_background_server_with_controller(
            temp_dir.path(),
            &BoundIdentityController {
                stop_calls: stop_calls.clone(),
            },
        )?);
        assert_eq!(*stop_calls.lock().unwrap(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn authenticated_relative_status_is_rewritten_to_the_canonical_socket() -> Result<()> {
        use std::{
            io::Write,
            os::unix::{fs::PermissionsExt, net::UnixListener},
            time::Instant,
        };

        fn relative_path(base: &Path, target: &Path) -> PathBuf {
            let base = base.components().collect::<Vec<_>>();
            let target = target.components().collect::<Vec<_>>();
            let shared = base
                .iter()
                .zip(&target)
                .take_while(|(left, right)| left == right)
                .count();
            let mut relative = PathBuf::new();
            for _ in shared..base.len() {
                relative.push("..");
            }
            for component in &target[shared..] {
                relative.push(component.as_os_str());
            }
            relative
        }

        let current_dir = std::fs::canonicalize(std::env::current_dir()?)?;
        let temp_dir = tempfile::Builder::new()
            .prefix("c")
            .rand_bytes(6)
            .tempdir()?;
        let coven_home = std::fs::canonicalize(temp_dir.path())?;
        ensure_private_coven_home(&coven_home)?;
        let socket = daemon_socket_path(&coven_home);
        assert_eq!(
            coven_home,
            std::fs::canonicalize(&coven_home)?,
            "relative-status fixture must measure and advertise its canonical home"
        );
        let workspace = std::fs::canonicalize(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .nth(2)
                .expect("workspace root"),
        )?;
        assert!(
            !coven_home.starts_with(&workspace),
            "relative-status fixture must not inherit checkout depth: {}",
            coven_home.display()
        );
        assert!(
            unix_socket_path_margin(&socket) >= MIN_TEST_SOCKET_PATH_MARGIN,
            "relative-status fixture needs at least {MIN_TEST_SOCKET_PATH_MARGIN} bytes of SUN_LEN headroom: {}",
            socket.display()
        );
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let relative_socket = relative_path(&current_dir, &std::fs::canonicalize(&socket)?)
            .to_string_lossy()
            .into_owned();
        let legacy_status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: relative_socket,
            process_creation_time: None,
        };
        write_status(&coven_home, &legacy_status)?;
        listener.set_nonblocking(true)?;
        let status_for_server = legacy_status.clone();
        let server = std::thread::spawn(move || -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let request = read_bounded_test_request(&mut stream, deadline)?;
                        assert!(request.starts_with("GET /health HTTP/1.1\r\n"));
                        let body = serde_json::json!({
                            "ok": true,
                            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                            "covenVersion": crate::api::coven_version(),
                            "capabilities": {
                                "sessions": true,
                                "events": true,
                                "eventCursor": "sequence",
                                "structuredErrors": true
                            },
                            "daemon": status_for_server,
                        })
                        .to_string();
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )?;
                        return Ok(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        });

        let state = background_server_status(&coven_home)?;
        server.join().expect("relative-status server")?;

        let running = match state {
            Some(DaemonStatusState::Running(status)) => status,
            other => anyhow::bail!("relative same-profile status was not running: {other:?}"),
        };
        let canonical_socket = std::fs::canonicalize(&socket)?;
        assert_eq!(Path::new(&running.socket), canonical_socket);
        let rewritten = read_status(&coven_home)?.expect("rewritten daemon status");
        assert_eq!(Path::new(&rewritten.socket), canonical_socket);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn copied_profile_status_cannot_select_another_profiles_socket() -> Result<()> {
        use std::{
            io::Write,
            os::unix::{fs::PermissionsExt, net::UnixListener},
            sync::{
                atomic::{AtomicBool, Ordering},
                Arc,
            },
            time::Instant,
        };

        fn serve_shutdown(
            listener: UnixListener,
            status: DaemonStatus,
            contacted: Arc<AtomicBool>,
        ) -> std::thread::JoinHandle<Result<()>> {
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_millis(500);
                loop {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            contacted.store(true, Ordering::Release);
                            let _request = read_bounded_test_request(&mut stream, deadline)?;
                            let body = serde_json::json!({
                                "ok": true,
                                "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                                "capabilities": { "structuredErrors": true },
                                "daemon": status,
                            })
                            .to_string();
                            write!(
                                stream,
                                "HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            )?;
                            return Ok(());
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if Instant::now() >= deadline {
                                return Ok(());
                            }
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            })
        }

        let root = tempfile::tempdir()?;
        let profile_a = root.path().join("profile-a");
        let profile_b = root.path().join("profile-b");
        ensure_private_coven_home(&profile_a)?;
        ensure_private_coven_home(&profile_b)?;
        let socket_b = daemon_socket_path(&profile_b);
        let listener_b = UnixListener::bind(&socket_b)?;
        std::fs::set_permissions(&socket_b, std::fs::Permissions::from_mode(0o600))?;
        let status_b = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: std::fs::canonicalize(&socket_b)?
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        write_status(&profile_a, &status_b)?;
        let contacted_b = Arc::new(AtomicBool::new(false));
        let server_b = serve_shutdown(listener_b, status_b, Arc::clone(&contacted_b));

        let cross_profile = stop_background_server(&profile_a);
        server_b.join().expect("profile B server thread")?;

        assert!(
            cross_profile.is_err(),
            "profile A must not accept profile B's copied status"
        );
        assert!(
            !contacted_b.load(Ordering::Acquire),
            "profile A connected to profile B's daemon"
        );

        let socket_a = daemon_socket_path(&profile_a);
        let listener_a = UnixListener::bind(&socket_a)?;
        std::fs::set_permissions(&socket_a, std::fs::Permissions::from_mode(0o600))?;
        let status_a = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-08-16T12:01:00Z".to_owned(),
            socket: std::fs::canonicalize(&socket_a)?
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        write_status(&profile_a, &status_a)?;
        let contacted_a = Arc::new(AtomicBool::new(false));
        let server_a = serve_shutdown(listener_a, status_a, Arc::clone(&contacted_a));

        assert!(stop_background_server(&profile_a)?);
        server_a.join().expect("profile A server thread")?;
        assert!(
            contacted_a.load(Ordering::Acquire),
            "same-profile stop did not reach its daemon"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn unix_verified_stop_never_signals_a_substituted_numeric_pid() -> Result<()> {
        // No latency is asserted: the peer is refused after one local round
        // trip, so this deadline is only a hang guard for that exchange.
        let (error, still_running) = stop_against_substituted_numeric_pid(
            LifecycleDeadline::after(Duration::from_secs(60))?,
        )?;
        assert!(
            error.to_string().contains("connected peer pid"),
            "unexpected identity rejection: {error:#}"
        );
        assert!(
            still_running,
            "a daemon connection closing must not authorize signaling its stale numeric PID"
        );
        Ok(())
    }

    /// A deadline that expires before the client connects used to strand the
    /// fixture's server in `accept`, hanging the test instead of reporting why
    /// the stop failed (macOS, parallel stress, sample retained on #1067).
    #[cfg(unix)]
    #[test]
    fn verified_stop_fixture_reports_an_expired_deadline_instead_of_hanging() -> Result<()> {
        let (error, still_running) =
            stop_against_substituted_numeric_pid(LifecycleDeadline::after(Duration::ZERO)?)?;
        assert!(error.to_string().contains("timed out"), "{error:#}");
        assert!(still_running);
        Ok(())
    }

    #[cfg(unix)]
    fn stop_against_substituted_numeric_pid(
        deadline: LifecycleDeadline,
    ) -> Result<(anyhow::Error, bool)> {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = tempfile::tempdir()?;
        ensure_private_coven_home(temp_dir.path())?;
        // Killed on every path; it only has to outlive the stop's deadline.
        struct KillOnDrop(std::process::Child);
        impl Drop for KillOnDrop {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Command::new("sleep")
            .arg("600")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("spawn substituted process")?;
        let mut substituted = KillOnDrop(child);
        let canonical_home = std::fs::canonicalize(temp_dir.path())?;
        let status = DaemonStatus {
            pid: substituted.0.id(),
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: daemon_socket_path(&canonical_home)
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let listener = UnixListener::bind(daemon_socket_path(temp_dir.path()))?;
        std::fs::set_permissions(
            daemon_socket_path(temp_dir.path()),
            std::fs::Permissions::from_mode(0o600),
        )?;
        let server_status = status.clone();
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut request = String::new();
            stream.read_to_string(&mut request)?;
            let (code, reason, body) =
                if request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n") {
                    (
                        202,
                        "Accepted",
                        serde_json::json!({
                            "ok": true,
                            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                            "capabilities": { "structuredErrors": true },
                            "daemon": server_status,
                        })
                        .to_string(),
                    )
                } else {
                    (
                        200,
                        "OK",
                        serde_json::json!({
                            "ok": true,
                            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                            "covenVersion": crate::api::coven_version(),
                            "capabilities": { "structuredErrors": true },
                            "daemon": server_status,
                        })
                        .to_string(),
                    )
                };
            write!(
                stream,
                "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
            Ok(())
        });

        let stopped =
            SystemDaemonStopController.stop_verified_daemon(&canonical_home, &status, deadline);
        // A client that gave up before connecting leaves the server in accept;
        // this connection releases it, and is refused if it already finished.
        match UnixStream::connect(daemon_socket_path(temp_dir.path())) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
            // Joining now could block forever on a server still in accept.
            Err(error) => anyhow::bail!("could not release the fixture server: {error}"),
        }
        let served = server.join().expect("substitute server thread");
        let still_running = substituted.0.try_wait()?.is_none();
        let error = match stopped {
            Ok(_) => anyhow::bail!("the connected peer must not authenticate a substituted pid"),
            Err(error) => error,
        };
        // The release connection sends nothing, so the server's own result
        // says nothing about the stop when the client never reached it.
        if error.to_string().contains("connected peer pid") {
            served?;
        }
        Ok((error, still_running))
    }

    #[test]
    fn background_server_status_returns_running_for_verified_daemon() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        let state = background_server_status_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: true,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: true,
                signaled: std::sync::Arc::default(),
            },
        )?;

        assert_eq!(state, Some(DaemonStatusState::Running(status)));
        Ok(())
    }

    #[test]
    fn background_server_status_returns_stale_without_clearing_live_unverified_pid() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        let state = background_server_status_with_controller(
            temp_dir.path(),
            &FakeStopController {
                pid_alive: true,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
        )?;

        assert_eq!(state, Some(DaemonStatusState::Stale(status.clone())));
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[test]
    fn reused_pid_fingerprint_mismatch_is_cleared_without_signaling() -> Result<()> {
        struct ReusedPidController {
            stop_calls: std::sync::Arc<std::sync::Mutex<usize>>,
        }

        impl DaemonStopController for ReusedPidController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                *self.stop_calls.lock().unwrap() += 1;
                Ok(VerifiedStopOutcome::Unverified)
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                Ok(RecordedProcessState::Mismatched)
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                Ok(false)
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-08-16T15:30:00Z".to_owned(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: Some(WindowsProcessCreationTime::new(41)?),
        };
        write_status(temp_dir.path(), &status)?;
        let stop_calls = std::sync::Arc::new(std::sync::Mutex::new(0));
        let controller = ReusedPidController {
            stop_calls: stop_calls.clone(),
        };

        assert_eq!(
            background_server_status_locked_with_controller(temp_dir.path(), &controller)?,
            None
        );
        assert!(
            !daemon_status_path(temp_dir.path()).exists(),
            "PID reuse must not leave lifecycle commands wedged on stale metadata"
        );
        assert_eq!(
            *stop_calls.lock().unwrap(),
            0,
            "status cleanup must never signal a mismatched process identity"
        );
        Ok(())
    }

    #[test]
    fn status_cleanup_cannot_delete_state_published_by_concurrent_startup() -> Result<()> {
        struct BlockingDeadStatusController {
            inspected: std::sync::mpsc::SyncSender<()>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }

        impl DaemonStopController for BlockingDeadStatusController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                panic!("status inspection must not stop a daemon")
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                Ok(RecordedProcessState::Gone)
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                self.inspected.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(false)
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let home = temp_dir.path().to_path_buf();
        let old = DaemonStatus {
            pid: 12345,
            started_at: "old".to_owned(),
            socket: test_daemon_status_socket(&home),
            process_creation_time: None,
        };
        let replacement = DaemonStatus {
            pid: 54321,
            started_at: "new".to_owned(),
            socket: test_daemon_status_socket(&home),
            process_creation_time: None,
        };
        write_status(&home, &old)?;

        let (inspected_tx, inspected_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let status_home = home.clone();
        let status_thread = std::thread::spawn(move || {
            background_server_status_locked_with_controller(
                &status_home,
                &BlockingDeadStatusController {
                    inspected: inspected_tx,
                    release: std::sync::Mutex::new(release_rx),
                },
            )
        });
        inspected_rx.recv_timeout(Duration::from_secs(2))?;

        let (attempting_tx, attempting_rx) = std::sync::mpsc::sync_channel(0);
        let (acquired_tx, acquired_rx) = std::sync::mpsc::sync_channel(0);
        let startup_home = home.clone();
        let expected_replacement = replacement.clone();
        let startup_thread = std::thread::spawn(move || -> Result<()> {
            attempting_tx.send(())?;
            let _lock = acquire_daemon_lifecycle_lock(&startup_home)?;
            acquired_tx.send(())?;
            write_status(&startup_home, &expected_replacement)
        });
        attempting_rx.recv_timeout(Duration::from_secs(2))?;
        assert!(
            acquired_rx
                .recv_timeout(Duration::from_millis(250))
                .is_err(),
            "startup acquired daemon.lock while stale cleanup was still inspecting state"
        );

        release_tx.send(())?;
        assert_eq!(status_thread.join().unwrap()?, None);
        acquired_rx.recv_timeout(Duration::from_secs(2))?;
        startup_thread.join().unwrap()?;

        assert_eq!(read_status(&home)?, Some(replacement));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn status_cleanup_cannot_delete_state_from_direct_serve_startup() -> Result<()> {
        struct BlockingDeadStatusController {
            inspected: std::sync::mpsc::SyncSender<()>,
            release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
        }

        impl DaemonStopController for BlockingDeadStatusController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                panic!("status inspection must not stop a daemon")
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                Ok(RecordedProcessState::Gone)
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                self.inspected.send(()).unwrap();
                self.release.lock().unwrap().recv().unwrap();
                Ok(false)
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let home = temp_dir.path().to_path_buf();
        let old = DaemonStatus {
            pid: 12345,
            started_at: "old".to_owned(),
            socket: daemon_socket_path(&home).to_string_lossy().into_owned(),
            process_creation_time: None,
        };
        let replacement = DaemonStatus {
            pid: 54321,
            started_at: "direct-serve".to_owned(),
            socket: daemon_socket_path(&home).to_string_lossy().into_owned(),
            process_creation_time: None,
        };
        write_status(&home, &old)?;

        let (inspected_tx, inspected_rx) = std::sync::mpsc::sync_channel(0);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(0);
        let status_home = home.clone();
        let status_thread = std::thread::spawn(move || {
            background_server_status_locked_with_controller(
                &status_home,
                &BlockingDeadStatusController {
                    inspected: inspected_tx,
                    release: std::sync::Mutex::new(release_rx),
                },
            )
        });
        inspected_rx.recv_timeout(Duration::from_secs(2))?;

        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
        let (finish_tx, finish_rx) = std::sync::mpsc::sync_channel(0);
        let startup_home = home.clone();
        let expected_replacement = replacement.clone();
        let startup_thread = std::thread::spawn(move || -> Result<()> {
            let _serve_lock = acquire_serve_lock(&startup_home)?;
            let _listener = bind_api_socket(&startup_home)?;
            write_status(&startup_home, &expected_replacement)?;
            ready_tx.send(())?;
            finish_rx.recv()?;
            Ok(())
        });
        ready_rx.recv_timeout(Duration::from_secs(2))?;

        release_tx.send(())?;
        let state = status_thread.join().expect("status thread")?;
        let status_after_cleanup = read_status(&home).ok().flatten();
        let socket_survived = daemon_socket_path(&home).exists();
        finish_tx.send(())?;
        startup_thread.join().expect("startup thread")?;

        assert_eq!(state, None);
        assert_eq!(status_after_cleanup, Some(replacement));
        assert!(
            socket_survived,
            "stale cleanup unlinked the direct serve process's bound socket"
        );
        Ok(())
    }

    #[test]
    fn ensure_background_server_starts_when_no_daemon_status_exists() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));
        let start_controller = FakeStartController {
            started: started.clone(),
            running_after_start: true,
        };

        let status = ensure_background_server_with_controllers(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "2026-04-27T10:00:00Z".to_string(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
            &start_controller,
        )?;

        assert_eq!(*started.lock().unwrap(), 1);
        assert_eq!(status.pid, 54321);
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        let log = std::fs::read_to_string(daemon_recovery_log_path(temp_dir.path()))?;
        let observations: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("startup_budget "))
            .map(|(_, observation)| observation)
            .collect();
        assert_eq!(observations.len(), 2);
        let mut previous = DAEMON_STARTUP_TIMEOUT.as_millis();
        for (observation, phase) in observations.iter().zip(["before-spawn", "after-spawn"]) {
            let remaining = observation
                .strip_prefix(&format!("phase={phase} remaining_ms="))
                .context("unexpected budget fields")?
                .parse::<u128>()?;
            assert!(remaining <= previous);
            previous = remaining;
        }
        Ok(())
    }

    struct RecoveringLifecycleStopController {
        recovered: Option<DaemonStatus>,
        authenticated: bool,
        stopped: std::sync::Arc<std::sync::Mutex<Vec<DaemonStatus>>>,
    }

    impl DaemonStopController for RecoveringLifecycleStopController {
        fn stop_verified_daemon(
            &self,
            _coven_home: &Path,
            status: &DaemonStatus,
            _deadline: LifecycleDeadline,
        ) -> Result<VerifiedStopOutcome> {
            self.stopped.lock().unwrap().push(status.clone());
            Ok(VerifiedStopOutcome::Exited)
        }

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
            Ok(RecordedProcessState::Gone)
        }

        fn status_matches_running_daemon(
            &self,
            _coven_home: &Path,
            status: &DaemonStatus,
            _deadline: LifecycleDeadline,
        ) -> Result<bool> {
            Ok(self.authenticated && self.recovered.as_ref() == Some(status))
        }

        fn status_from_default_socket(
            &self,
            _coven_home: &Path,
            _deadline: LifecycleDeadline,
        ) -> Result<Option<DaemonStatus>> {
            Ok(self.recovered.clone())
        }
    }

    #[test]
    fn restart_recovers_and_stops_live_daemon_when_status_is_missing_or_corrupt() -> Result<()> {
        for corrupt in [false, true] {
            let temp_dir = tempfile::tempdir()?;
            if corrupt {
                write_test_daemon_status_text(temp_dir.path(), "{not json\n")?;
            }
            let recovered = DaemonStatus {
                pid: 12345,
                started_at: "old".to_string(),
                socket: test_daemon_status_socket(temp_dir.path()),
                process_creation_time: None,
            };
            let stopped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let started = std::sync::Arc::new(std::sync::Mutex::new(0));

            let (was_running, replacement) = restart_background_server_with_controllers_until(
                temp_dir.path(),
                Path::new("/usr/bin/coven"),
                "new".to_string(),
                &RecoveringLifecycleStopController {
                    recovered: Some(recovered.clone()),
                    authenticated: true,
                    stopped: stopped.clone(),
                },
                &FakeStartController {
                    started: started.clone(),
                    running_after_start: true,
                },
                LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
            )?;

            assert!(was_running, "recovery mode corrupt={corrupt}");
            assert_eq!(&*stopped.lock().unwrap(), &[recovered]);
            assert_eq!(*started.lock().unwrap(), 1);
            assert_eq!(read_status(temp_dir.path())?, Some(replacement));
        }
        Ok(())
    }

    #[test]
    fn restart_recovers_live_default_socket_after_corrupt_recorded_identity() -> Result<()> {
        struct ReauthenticatingStopController {
            recovered: DaemonStatus,
            stopped: std::sync::Arc<std::sync::Mutex<Vec<DaemonStatus>>>,
        }

        impl DaemonStopController for ReauthenticatingStopController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                self.stopped.lock().unwrap().push(status.clone());
                Ok(if status == &self.recovered {
                    VerifiedStopOutcome::Exited
                } else {
                    VerifiedStopOutcome::Unverified
                })
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                Ok(RecordedProcessState::Gone)
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                Ok(status == &self.recovered)
            }

            fn status_from_default_socket(
                &self,
                _coven_home: &Path,
                _deadline: LifecycleDeadline,
            ) -> Result<Option<DaemonStatus>> {
                Ok(Some(self.recovered.clone()))
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let socket = test_daemon_status_socket(temp_dir.path());
        let corrupt = DaemonStatus {
            pid: 11111,
            started_at: "corrupt".to_string(),
            socket: socket.clone(),
            process_creation_time: None,
        };
        let recovered = DaemonStatus {
            pid: 22222,
            started_at: "authenticated".to_string(),
            socket,
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &corrupt)?;
        let stopped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));

        restart_background_server_with_controllers_until(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "new".to_string(),
            &ReauthenticatingStopController {
                recovered: recovered.clone(),
                stopped: stopped.clone(),
            },
            &FakeStartController {
                started: started.clone(),
                running_after_start: true,
            },
            LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
        )?;

        assert_eq!(&*stopped.lock().unwrap(), &[corrupt, recovered]);
        assert_eq!(*started.lock().unwrap(), 1);
        Ok(())
    }

    #[test]
    fn stop_recovers_authenticated_default_after_untrusted_status_read() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let recovered = DaemonStatus {
            pid: 22222,
            started_at: "authenticated".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        let controller = RecoveringLifecycleStopController {
            recovered: Some(recovered.clone()),
            authenticated: true,
            stopped: std::sync::Arc::default(),
        };

        let status = resolve_status_read_for_stop(
            temp_dir.path(),
            &controller,
            LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
            Err(anyhow::anyhow!(
                "daemon status contained an untrusted profile identity"
            )),
        )?;

        assert_eq!(status, Some(recovered));
        Ok(())
    }

    #[test]
    fn restart_without_status_or_live_default_socket_starts_exactly_once() -> Result<()> {
        for corrupt in [false, true] {
            let temp_dir = tempfile::tempdir()?;
            if corrupt {
                write_test_daemon_status_text(temp_dir.path(), "{not json\n")?;
            }
            let stopped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let started = std::sync::Arc::new(std::sync::Mutex::new(0));

            let (was_running, replacement) = restart_background_server_with_controllers_until(
                temp_dir.path(),
                Path::new("/usr/bin/coven"),
                "new".to_string(),
                &RecoveringLifecycleStopController {
                    recovered: None,
                    authenticated: false,
                    stopped: stopped.clone(),
                },
                &FakeStartController {
                    started: started.clone(),
                    running_after_start: true,
                },
                LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
            )?;

            assert!(!was_running, "no-daemon mode corrupt={corrupt}");
            assert!(stopped.lock().unwrap().is_empty());
            assert_eq!(*started.lock().unwrap(), 1);
            assert_eq!(read_status(temp_dir.path())?, Some(replacement));
        }
        Ok(())
    }

    #[test]
    fn restart_never_spawns_from_an_unauthenticated_default_socket_status() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let recovered = DaemonStatus {
            pid: 12345,
            started_at: "untrusted".to_string(),
            socket: daemon_socket_path(temp_dir.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));

        let error = restart_background_server_with_controllers_until(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "new".to_string(),
            &RecoveringLifecycleStopController {
                recovered: Some(recovered),
                authenticated: false,
                stopped: std::sync::Arc::default(),
            },
            &FakeStartController {
                started: started.clone(),
                running_after_start: true,
            },
            LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
        )
        .expect_err("an unauthenticated recovery candidate must fail closed");

        assert!(error.to_string().contains("authenticate"));
        assert_eq!(*started.lock().unwrap(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ensure_background_server_passes_the_canonical_home_through_startup() -> Result<()> {
        struct RecordingStartController {
            homes: std::sync::Arc<std::sync::Mutex<Vec<PathBuf>>>,
        }

        impl DaemonStartController for RecordingStartController {
            fn start_background_server(
                &self,
                coven_home: &Path,
                _current_exe: &Path,
                started_at: String,
            ) -> Result<DaemonStatus> {
                self.homes.lock().unwrap().push(coven_home.to_path_buf());
                let status = DaemonStatus {
                    pid: 54321,
                    started_at,
                    socket: daemon_socket_path(coven_home)
                        .to_string_lossy()
                        .into_owned(),
                    process_creation_time: None,
                };
                write_status(coven_home, &status)?;
                Ok(status)
            }

            fn wait_for_running_daemon(
                &self,
                coven_home: &Path,
                status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<Option<DaemonStatus>> {
                self.homes.lock().unwrap().push(coven_home.to_path_buf());
                Ok(Some(status.clone()))
            }
        }

        let temp_dir = tempfile::tempdir()?;
        std::fs::create_dir(temp_dir.path().join("nested"))?;
        let selected_home = temp_dir.path().join("nested").join("..");
        let canonical_home = std::fs::canonicalize(temp_dir.path())?;
        let homes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        ensure_background_server_with_controllers(
            &selected_home,
            Path::new("/usr/bin/coven"),
            "2026-04-27T10:00:00Z".to_owned(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
            &RecordingStartController {
                homes: homes.clone(),
            },
        )?;

        assert_eq!(
            *homes.lock().unwrap(),
            vec![canonical_home.clone(), canonical_home]
        );
        Ok(())
    }

    #[test]
    fn ensure_background_server_reuses_verified_running_daemon() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));

        let ensured = ensure_background_server_with_controllers(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "2026-04-27T10:00:00Z".to_string(),
            &FakeStopController {
                pid_alive: true,
                exited_after_signal: false,
                signal_error: None,
                verified_daemon: true,
                signaled: std::sync::Arc::default(),
            },
            &FakeStartController {
                started: started.clone(),
                running_after_start: true,
            },
        )?;

        assert_eq!(ensured, status);
        assert_eq!(*started.lock().unwrap(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn daemon_status_from_default_socket_returns_none_when_socket_is_absent() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;

        assert_eq!(daemon_status_from_default_socket(temp_dir.path())?, None);

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ensure_background_server_reuses_daemon_recovered_from_default_socket() -> Result<()> {
        use crate::api::NoopSessionRuntime;
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let canonical_home = std::fs::canonicalize(temp_dir.path())?;
        let status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: daemon_socket_path(&canonical_home)
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let listener = bind_api_socket(temp_dir.path())?;
        let home = temp_dir.path().to_path_buf();
        let server_status = status.clone();
        let server = thread::spawn(move || -> Result<()> {
            let runtime = NoopSessionRuntime;
            for _ in 0..2 {
                serve_next_connection(&listener, &home, Some(server_status.clone()), &runtime)?;
            }
            Ok(())
        });
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));

        let ensured = ensure_background_server_with_controllers(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "2026-04-27T10:00:00Z".to_string(),
            &SystemDaemonStopController,
            &FakeStartController {
                started: started.clone(),
                running_after_start: true,
            },
        )?;

        if ensured != status {
            for _ in 0..2 {
                if let Ok(mut stream) = UnixStream::connect(daemon_socket_path(temp_dir.path())) {
                    let _ = stream.write_all(b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n");
                    let mut response = String::new();
                    let _ = stream.read_to_string(&mut response);
                }
            }
        }
        server.join().expect("server thread")?;

        assert_eq!(ensured, status);
        assert_eq!(*started.lock().unwrap(), 0);
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ensure_background_server_recovers_live_daemon_when_status_pid_is_stale() -> Result<()> {
        use crate::api::NoopSessionRuntime;
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let canonical_home = std::fs::canonicalize(temp_dir.path())?;
        let recovered = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: daemon_socket_path(&canonical_home)
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let stale = DaemonStatus {
            // Keep this within the range Linux `kill -0` treats as a plain
            // PID; u32::MAX can be interpreted as -1 by the shell utility.
            pid: 999_999,
            started_at: "2026-04-27T09:00:00Z".to_string(),
            socket: daemon_socket_path(&canonical_home)
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &stale)?;
        let listener = bind_api_socket(temp_dir.path())?;
        let home = temp_dir.path().to_path_buf();
        let server_status = recovered.clone();
        let server = thread::spawn(move || -> Result<()> {
            let runtime = NoopSessionRuntime;
            for _ in 0..3 {
                serve_next_connection(&listener, &home, Some(server_status.clone()), &runtime)?;
            }
            Ok(())
        });
        let started = std::sync::Arc::new(std::sync::Mutex::new(0));

        let ensured = ensure_background_server_with_controllers(
            temp_dir.path(),
            Path::new("/usr/bin/coven"),
            "2026-04-27T10:00:00Z".to_string(),
            &SystemDaemonStopController,
            &FakeStartController {
                started: started.clone(),
                running_after_start: true,
            },
        )?;

        if ensured != recovered {
            for _ in 0..3 {
                if let Ok(mut stream) = UnixStream::connect(daemon_socket_path(temp_dir.path())) {
                    let _ = stream.write_all(b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n");
                    let mut response = String::new();
                    let _ = stream.read_to_string(&mut response);
                }
            }
        }
        server.join().expect("server thread")?;

        assert_eq!(ensured, recovered);
        assert_eq!(*started.lock().unwrap(), 0);
        assert_eq!(read_status(temp_dir.path())?, Some(recovered));
        Ok(())
    }

    #[test]
    fn lifecycle_preserves_status_when_pid_liveness_is_ambiguous() -> Result<()> {
        struct AmbiguousPidController;

        impl DaemonStopController for AmbiguousPidController {
            fn stop_verified_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<VerifiedStopOutcome> {
                panic!("status inspection must not stop a daemon")
            }

            fn recorded_process_state(
                &self,
                _status: &DaemonStatus,
            ) -> Result<RecordedProcessState> {
                anyhow::bail!("process identity could not be inspected")
            }

            fn status_matches_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<bool> {
                Ok(false)
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_owned(),
            socket: test_daemon_status_socket(temp_dir.path()),
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        let error =
            background_server_status_with_controller(temp_dir.path(), &AmbiguousPidController)
                .expect_err("ambiguous PID liveness must fail closed");
        assert!(error
            .to_string()
            .contains("could not determine whether Coven daemon pid 12345 is alive"));
        assert_eq!(read_status(temp_dir.path())?, Some(status));
        Ok(())
    }

    struct FakeStopController {
        pid_alive: bool,
        exited_after_signal: bool,
        signal_error: Option<String>,
        verified_daemon: bool,
        signaled: std::sync::Arc<std::sync::Mutex<usize>>,
    }

    impl DaemonStopController for FakeStopController {
        fn stop_verified_daemon(
            &self,
            _coven_home: &Path,
            _status: &DaemonStatus,
            _deadline: LifecycleDeadline,
        ) -> Result<VerifiedStopOutcome> {
            if !self.verified_daemon {
                return Ok(VerifiedStopOutcome::Unverified);
            }
            *self.signaled.lock().unwrap() += 1;
            match &self.signal_error {
                Some(_) if !self.pid_alive => Ok(VerifiedStopOutcome::Exited),
                Some(error) => anyhow::bail!(error.clone()),
                None if self.exited_after_signal => Ok(VerifiedStopOutcome::Exited),
                None => Ok(VerifiedStopOutcome::TimedOut),
            }
        }

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
            Ok(if self.pid_alive {
                RecordedProcessState::Matching
            } else {
                RecordedProcessState::Gone
            })
        }

        fn status_matches_running_daemon(
            &self,
            _coven_home: &Path,
            _status: &DaemonStatus,
            _deadline: LifecycleDeadline,
        ) -> Result<bool> {
            Ok(self.verified_daemon)
        }
    }

    struct FakeStartController {
        started: std::sync::Arc<std::sync::Mutex<usize>>,
        running_after_start: bool,
    }

    impl DaemonStartController for FakeStartController {
        fn start_background_server(
            &self,
            coven_home: &Path,
            _current_exe: &Path,
            started_at: String,
        ) -> Result<DaemonStatus> {
            *self.started.lock().unwrap() += 1;
            let status = DaemonStatus {
                pid: 54321,
                started_at,
                socket: test_daemon_status_socket(coven_home),
                process_creation_time: None,
            };
            write_status(coven_home, &status)?;
            Ok(status)
        }

        fn wait_for_running_daemon(
            &self,
            _coven_home: &Path,
            status: &DaemonStatus,
            _deadline: LifecycleDeadline,
        ) -> Result<Option<DaemonStatus>> {
            Ok(self.running_after_start.then(|| status.clone()))
        }
    }

    #[test]
    fn managed_start_returns_the_authenticated_child_identity() -> Result<()> {
        struct VerifiedIdentityStart {
            health: DaemonStatus,
        }

        impl DaemonStartController for VerifiedIdentityStart {
            fn start_background_server(
                &self,
                _coven_home: &Path,
                _current_exe: &Path,
                started_at: String,
            ) -> Result<DaemonStatus> {
                Ok(DaemonStatus {
                    pid: self.health.pid,
                    started_at,
                    socket: self.health.socket.clone(),
                    process_creation_time: None,
                })
            }

            fn wait_for_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                _deadline: LifecycleDeadline,
            ) -> Result<Option<DaemonStatus>> {
                Ok(Some(self.health.clone()))
            }
        }

        let temp_dir = tempfile::tempdir()?;
        let health = DaemonStatus {
            pid: 54321,
            started_at: "2026-08-16T15:30:00Z".to_owned(),
            socket: daemon_startup_status_socket(temp_dir.path())?,
            process_creation_time: Some(WindowsProcessCreationTime::new(134_157_822_123_456_789)?),
        };
        let ensured = ensure_background_server_with_controllers(
            temp_dir.path(),
            Path::new("/usr/local/bin/coven"),
            health.started_at.clone(),
            &FakeStopController {
                pid_alive: false,
                exited_after_signal: true,
                signal_error: None,
                verified_daemon: false,
                signaled: std::sync::Arc::default(),
            },
            &VerifiedIdentityStart {
                health: health.clone(),
            },
        )?;

        assert_eq!(ensured, health);
        Ok(())
    }

    #[test]
    fn builds_background_server_spawn_spec() {
        let spec = background_server_spec(
            Path::new("/usr/local/bin/coven"),
            Path::new("/tmp/coven-home"),
            "2026-08-16T15:30:00.000000000Z",
        );

        assert_eq!(spec.program, PathBuf::from("/usr/local/bin/coven"));
        assert_eq!(
            spec.args,
            vec![
                "daemon".to_string(),
                "serve".to_string(),
                "--managed-started-at".to_string(),
                "2026-08-16T15:30:00.000000000Z".to_string(),
            ]
        );
        assert_eq!(spec.coven_home, PathBuf::from("/tmp/coven-home"));
    }

    #[cfg(unix)]
    #[test]
    fn managed_launcher_rejects_non_utf8_home_before_spawn_or_artifacts() -> Result<()> {
        use std::{cell::Cell, ffi::OsString, os::unix::ffi::OsStringExt};

        let test_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root")
            .join("c");
        std::fs::create_dir_all(&test_root)?;
        let root = tempfile::tempdir_in(test_root)?;
        let coven_home = root
            .path()
            .join(OsString::from_vec(b"non-utf8-\xff".to_vec()));
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::create_dir(&coven_home)?;
            std::fs::set_permissions(&coven_home, std::fs::Permissions::from_mode(0o700))?;
        }
        let spawned = Cell::new(false);

        let error = start_background_server_with_spawn(
            &coven_home,
            Path::new("/usr/local/bin/coven"),
            "2026-08-16T15:30:00Z".to_owned(),
            |_| {
                spawned.set(true);
                Ok(4242)
            },
        )
        .expect_err("non-UTF-8 lifecycle state must be rejected before child launch");

        assert!(
            !spawned.get(),
            "the daemon child launch must not be attempted"
        );
        assert!(
            error.to_string().contains("valid UTF-8"),
            "error must explain the JSON path requirement: {error:#}"
        );
        assert!(!daemon_socket_path(&coven_home).exists());
        assert!(!daemon_status_path(&coven_home).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn direct_serve_rejects_non_utf8_home_before_lifecycle_state() -> Result<()> {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        let test_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root")
            .join("c");
        std::fs::create_dir_all(&test_root)?;
        let root = tempfile::tempdir_in(test_root)?;
        let coven_home = root
            .path()
            .join(OsString::from_vec(b"serve-non-utf8-\xff".to_vec()));

        let error = serve_forever(&coven_home, "2026-08-16T15:30:00Z".to_owned(), None, &[])
            .expect_err("direct serve must reject non-UTF-8 lifecycle state before startup");

        assert!(
            error.to_string().contains("valid UTF-8"),
            "error must explain the JSON path requirement: {error:#}"
        );
        assert!(!daemon_socket_path(&coven_home).exists());
        assert!(!daemon_status_path(&coven_home).exists());
        assert!(!daemon_lifecycle_lock_path(&coven_home).exists());
        assert!(!daemon_serve_lock_path(&coven_home).exists());
        assert!(!coven_home.join("coven.sqlite3").exists());
        Ok(())
    }

    #[test]
    fn managed_launcher_never_overwrites_status_already_published_by_child() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let started_at = "2026-08-16T15:30:00.000000000Z";
        let socket = daemon_startup_status_socket(temp_dir.path())?;

        let launched = start_background_server_with_spawn(
            temp_dir.path(),
            Path::new("/usr/local/bin/coven"),
            started_at.to_owned(),
            |_| {
                std::fs::write(
                    daemon_status_path(temp_dir.path()),
                    serde_json::to_vec(&serde_json::json!({
                        "pid": 4242,
                        "startedAt": started_at,
                        "socket": socket,
                        "_publisher": "child",
                    }))?,
                )?;
                Ok(4242)
            },
        )?;

        assert_eq!(launched.pid, 4242);
        assert_eq!(launched.started_at, started_at);
        let serialized = std::fs::read_to_string(daemon_status_path(temp_dir.path()))?;
        assert!(
            serialized.contains(r#""_publisher":"child""#),
            "the launcher republished daemon.json after the child: {serialized}"
        );
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_background_daemon_spawn_is_detached() {
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

        let flags = windows_daemon_creation_flags();

        assert_ne!(flags & DETACHED_PROCESS, 0);
        assert_ne!(flags & CREATE_NEW_PROCESS_GROUP, 0);
    }

    #[cfg(unix)]
    #[test]
    fn serves_health_over_unix_socket() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: daemon_socket_path(temp_dir.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let listener = bind_api_socket(temp_dir.path())?;
        let home = temp_dir.path().to_path_buf();
        let runtime = LiveSessionRuntime::default();
        let server =
            thread::spawn(move || serve_next_connection(&listener, &home, Some(status), &runtime));

        let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
        stream.write_all(b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n")?;
        finish_daemon_request(&stream)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;

        server.join().expect("server thread panicked")?;
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains(r#""ok":true"#));
        assert!(response.contains(r#""apiVersion":"coven.daemon.v1""#));
        assert!(response.contains(r#""pid":12345"#));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn serves_memory_overview_over_unix_socket() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let memory_dir = temp_dir.path().join("memory").join("sage");
        std::fs::create_dir_all(&memory_dir)?;
        std::fs::write(memory_dir.join("notes.md"), "Durable fact.")?;
        let listener = bind_api_socket(temp_dir.path())?;
        let home = temp_dir.path().to_path_buf();
        let runtime = LiveSessionRuntime::default();
        let server = thread::spawn(move || serve_next_connection(&listener, &home, None, &runtime));

        let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
        stream.write_all(b"GET /api/v1/memory/overview HTTP/1.1\r\nHost: coven\r\n\r\n")?;
        finish_daemon_request(&stream)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        server.join().expect("server thread panicked")?;

        assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
        assert!(response.contains(r#""entries":1"#), "got: {response}");
        assert!(response.contains(r#""detail":true"#), "got: {response}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn forwards_http_request_body_to_api() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        crate::store::insert_session(
            &conn,
            &crate::store::SessionRecord {
                id: "session-1".to_string(),
                project_root: "/repo".to_string(),
                harness: "codex".to_string(),
                title: "hello from coven".to_string(),
                status: "running".to_string(),
                exit_code: None,
                archived_at: None,
                created_at: "2026-04-27T10:00:00Z".to_string(),
                updated_at: "2026-04-27T10:00:00Z".to_string(),
                conversation_id: None,
                familiar_id: None,
                execution_binding: None,
                labels: Vec::new(),
                visibility: "private".to_string(),
                external: false,
                transcript_path: None,
            },
        )?;
        let listener = bind_api_socket(temp_dir.path())?;
        let home = temp_dir.path().to_path_buf();
        let runtime = LiveSessionRuntime::default();
        runtime.register(
            "session-1".to_string(),
            Box::new(SharedBuffer::default()),
            Box::new(RecordingKiller::default()),
        )?;
        let server = thread::spawn(move || serve_next_connection(&listener, &home, None, &runtime));

        let body = r#"{"data":"hello over socket"}"#;
        let request = format!(
            "POST /sessions/session-1/input HTTP/1.1\r\nHost: coven\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
        stream.write_all(request.as_bytes())?;
        finish_daemon_request(&stream)?;
        let mut response = String::new();
        stream.read_to_string(&mut response)?;

        server.join().expect("server thread panicked")?;
        let events = crate::store::list_events(&conn, "session-1")?;
        assert!(response.starts_with("HTTP/1.1 202 Accepted"));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "input");
        assert!(events[0].payload_json.contains("hello over socket"));
        Ok(())
    }

    #[test]
    fn records_output_and_exit_events_for_live_session() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut session = session_record("session-1");
        session.status = "running".to_string();
        crate::store::insert_session(&conn, &session)?;
        drop(conn);

        record_session_event(
            temp_dir.path(),
            "session-1",
            "output",
            json!({ "data": "hello from pty" }),
        )?;
        record_session_exit(
            temp_dir.path(),
            "session-1",
            pty_runner::PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let sessions = crate::store::list_sessions(&conn)?;
        let events = crate::store::list_events(&conn, "session-1")?;
        assert_eq!(session_status(&sessions, "session-1"), "completed");
        assert_eq!(events.len(), 2);
        let output = events.iter().find(|event| event.kind == "output").unwrap();
        let exit = events.iter().find(|event| event.kind == "exit").unwrap();
        assert!(output.payload_json.contains("hello from pty"));
        assert!(exit.payload_json.contains("completed"));
        Ok(())
    }

    #[test]
    fn exit_event_does_not_overwrite_killed_session_status() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut session = session_record("session-1");
        session.status = "killed".to_string();
        crate::store::insert_session(&conn, &session)?;
        drop(conn);

        record_session_exit(
            temp_dir.path(),
            "session-1",
            pty_runner::PtyRunResult {
                status: "failed",
                exit_code: Some(1),
            },
        )?;

        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let sessions = crate::store::list_sessions(&conn)?;
        assert_eq!(session_status(&sessions, "session-1"), "killed");
        Ok(())
    }

    #[test]
    fn clean_exit_on_conversational_session_persists_as_idle() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut session = session_record("session-1");
        session.status = "running".to_string();
        session.conversation_id = Some("conv-abc".to_string());
        crate::store::insert_session(&conn, &session)?;
        drop(conn);

        record_session_exit(
            temp_dir.path(),
            "session-1",
            pty_runner::PtyRunResult {
                status: "completed",
                exit_code: Some(0),
            },
        )?;

        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let stored = crate::store::get_session(&conn, "session-1")?.unwrap();
        // Persisted status is `idle` (conversation still extendable), exit code is
        // preserved so consumers can see the prior child exited cleanly, and the
        // `exit` event still says `completed` so transcripts remain accurate.
        assert_eq!(stored.status, "idle");
        assert_eq!(stored.exit_code, Some(0));
        let events = crate::store::list_events(&conn, "session-1")?;
        let exit = events.iter().find(|event| event.kind == "exit").unwrap();
        assert!(exit.payload_json.contains("\"status\":\"completed\""));
        Ok(())
    }

    #[test]
    fn failed_exit_on_conversational_session_still_marks_failed() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let mut session = session_record("session-1");
        session.status = "running".to_string();
        session.conversation_id = Some("conv-abc".to_string());
        crate::store::insert_session(&conn, &session)?;
        drop(conn);

        record_session_exit(
            temp_dir.path(),
            "session-1",
            pty_runner::PtyRunResult {
                status: "failed",
                exit_code: Some(2),
            },
        )?;

        let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
        let sessions = crate::store::list_sessions(&conn)?;
        assert_eq!(session_status(&sessions, "session-1"), "failed");
        Ok(())
    }

    fn session_record(id: &str) -> crate::store::SessionRecord {
        crate::store::SessionRecord {
            id: id.to_string(),
            project_root: "/repo".to_string(),
            harness: "codex".to_string(),
            title: format!("Session {id}"),
            status: "running".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-04-27T07:00:00Z".to_string(),
            updated_at: "2026-04-27T07:00:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    fn session_status(sessions: &[crate::store::SessionRecord], id: &str) -> String {
        sessions
            .iter()
            .find(|session| session.id == id)
            .map(|session| session.status.clone())
            .unwrap_or_default()
    }

    #[cfg(windows)]
    #[test]
    fn serves_health_over_windows_named_pipe() -> Result<()> {
        use interprocess::{
            local_socket::{prelude::*, GenericNamespaced, ListenerOptions},
            os::windows::local_socket::ListenerOptionsExt,
        };
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let pipe_name = windows_pipe_name(temp_dir.path())?;

        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("pipe name");
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind pipe");

        let server_pid = std::process::id();
        let server_creation_time = coven_client::windows_process_creation_time(server_pid)
            .map_err(anyhow::Error::new)?
            .context("test named-pipe server process was not live")?;
        let status = DaemonStatus {
            pid: server_pid,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: pipe_name.clone(),
            process_creation_time: Some(WindowsProcessCreationTime::new(server_creation_time)?),
        };
        let home = temp_dir.path().to_path_buf();
        let runtime = LiveSessionRuntime::default();
        let server = thread::spawn(move || {
            for _ in 0..2 {
                let conn = listener.incoming().next().expect("accept").expect("stream");
                handle_http_stream(
                    &conn,
                    &conn,
                    &home,
                    Some(status.clone()),
                    &runtime,
                    None,
                    HostGuard::Disabled,
                )?;
            }
            Ok::<_, anyhow::Error>(())
        });

        let probed_status =
            daemon_status_from_windows_pipe(&pipe_name)?.expect("probe running daemon status");
        assert_eq!(probed_status.pid, server_pid);
        assert_eq!(
            probed_status
                .process_creation_time
                .map(WindowsProcessCreationTime::get),
            Some(server_creation_time)
        );

        let (status_code, response) = coven_client::probe_windows_daemon_health(
            &pipe_name,
            // Windows CI runners can take longer than one second to schedule
            // the server thread while the Rust suite is busy.
            Duration::from_secs(5),
        )
        .map_err(anyhow::Error::new)?
        .expect("connect to owner-safe daemon pipe");
        assert_eq!(status_code, 200);
        let response = String::from_utf8(response)?;
        assert!(response.contains("\"apiVersion\""), "got: {response}");
        let response: serde_json::Value = serde_json::from_str(&response)?;
        assert_eq!(response["daemon"]["pid"], server_pid);
        assert_eq!(
            response["daemon"]["processCreationTime"],
            server_creation_time.to_string()
        );
        server.join().expect("server thread")?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn shared_windows_probe_deadline_bounds_a_busy_pipe() -> Result<()> {
        use interprocess::{
            local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Stream},
            os::windows::local_socket::ListenerOptionsExt,
        };

        let temp_dir = tempfile::tempdir()?;
        let pipe_name = windows_pipe_name(temp_dir.path())?;
        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("pipe name");
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind pipe");
        let client_name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("client pipe name");
        let _busy_client = Stream::connect(client_name).expect("occupy pipe instance");

        let started = Instant::now();
        let _ = coven_client::probe_windows_daemon_health(&pipe_name, Duration::from_millis(50));

        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a busy named pipe must not invoke an infinite WaitNamedPipeW"
        );
        drop(listener);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_discovery_retries_a_busy_pipe_until_an_owner_only_instance_is_available(
    ) -> Result<()> {
        use coven_client::DaemonEndpoint;
        use interprocess::{
            local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Stream},
            os::windows::local_socket::ListenerOptionsExt,
            TryClone,
        };
        use std::sync::mpsc;

        let temp_dir = tempfile::tempdir()?;
        let pipe_name = windows_pipe_name(temp_dir.path())?;
        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("busy pipe name");
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind busy pipe");
        let client_name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("busy client pipe name");
        let busy_client = Stream::connect(client_name).expect("occupy pipe instance");
        let descriptor = owner_only_pipe_security_descriptor()?;
        let replacement_name = pipe_name
            .to_ns_name::<GenericNamespaced>()
            .expect("replacement pipe name");
        let (replacement_ready_tx, replacement_ready_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let replacement = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(busy_client);
            drop(listener);
            let deadline = Instant::now() + Duration::from_secs(2);
            let replacement = loop {
                match ListenerOptions::new()
                    .name(replacement_name.clone())
                    .security_descriptor(
                        descriptor
                            .try_clone()
                            .expect("clone owner-only pipe descriptor"),
                    )
                    .create_sync()
                {
                    Ok(listener) => break listener,
                    Err(error) if Instant::now() < deadline => {
                        let _ = error;
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("replace released busy pipe: {error}"),
                }
            };
            replacement_ready_tx
                .send(())
                .expect("report replacement pipe");
            release_rx.recv().expect("release replacement pipe");
            drop(replacement);
        });

        let started = Instant::now();
        let endpoint = DaemonEndpoint::discover(temp_dir.path()).map_err(anyhow::Error::new);
        let discovery_elapsed = started.elapsed();
        replacement_ready_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("replacement pipe became available");
        let owner_local = endpoint
            .as_ref()
            .is_ok_and(|endpoint| endpoint.is_owner_local());
        release_tx.send(()).expect("release replacement listener");
        replacement.join().expect("replacement pipe thread");
        let _endpoint = endpoint?;
        assert!(owner_local);
        assert!(
            discovery_elapsed >= Duration::from_millis(25),
            "discovery did not exercise the busy-instance retry"
        );
        assert!(discovery_elapsed < Duration::from_secs(2));
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn windows_discovery_fails_a_persistently_busy_pipe_within_its_budget() -> Result<()> {
        use coven_client::DaemonEndpoint;
        use interprocess::{
            local_socket::{prelude::*, GenericNamespaced, ListenerOptions, Stream},
            os::windows::local_socket::ListenerOptionsExt,
        };

        let temp_dir = tempfile::tempdir()?;
        let pipe_name = windows_pipe_name(temp_dir.path())?;
        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("busy pipe name");
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind busy pipe");
        let client_name = pipe_name
            .to_ns_name::<GenericNamespaced>()
            .expect("busy client pipe name");
        let busy_client = Stream::connect(client_name).expect("occupy pipe instance");

        let started = Instant::now();
        let result = DaemonEndpoint::discover(temp_dir.path());

        assert!(result.is_err(), "persistently busy pipe was discovered");
        assert!(
            started.elapsed() >= Duration::from_millis(250),
            "busy discovery failed fast instead of sharing its retry deadline"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "busy discovery exceeded its two-second budget"
        );
        drop(busy_client);
        drop(listener);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn owner_only_pipe_security_descriptor_has_explicit_token_user_owner() -> Result<()> {
        use interprocess::os::windows::security_descriptor::AsSecurityDescriptorExt;
        use windows_sys::Win32::Security::EqualSid;

        let descriptor = owner_only_pipe_security_descriptor()?;
        let (owner, defaulted) = descriptor.owner()?;
        let current_user = current_windows_user_sid()?;

        assert!(!owner.is_null());
        assert!(!defaulted);
        assert_ne!(
            unsafe { EqualSid(owner.cast_mut(), current_user.as_ptr()) },
            0
        );
        assert!(descriptor.dacl()?.is_some());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn client_accepts_object_manager_mapped_owner_only_pipe_and_status_acls() -> Result<()> {
        use coven_client::DaemonEndpoint;
        use interprocess::{
            local_socket::{prelude::*, GenericNamespaced, ListenerOptions},
            os::windows::local_socket::ListenerOptionsExt,
        };

        let temp_dir = tempfile::tempdir()?;
        ensure_private_coven_home(temp_dir.path())?;
        let pipe_name = windows_pipe_name(temp_dir.path())?;
        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("daemon pipe name");
        let _listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind owner-only pipe");
        let status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-08-16T12:00:00Z".to_owned(),
            socket: pipe_name,
            process_creation_time: None,
        };
        write_status(temp_dir.path(), &status)?;

        let serialized = coven_client::read_windows_daemon_status_for_lifecycle(temp_dir.path())
            .map_err(anyhow::Error::new)?
            .context("read hardened status")?;
        assert_eq!(parse_daemon_status(&serialized)?, status);
        DaemonEndpoint::discover(temp_dir.path()).map_err(anyhow::Error::new)?;
        Ok(())
    }

    fn serve_legacy_pipe_fixture_connection<R: Read, W: Write>(
        read: R,
        write: W,
        home: &Path,
        status: &DaemonStatus,
        ordinal: usize,
    ) -> Result<bool> {
        let mut reader = BufReader::new(read);
        if reader
            .fill_buf()
            .with_context(|| format!("inspect legacy fixture connection {ordinal}"))?
            .is_empty()
        {
            return Ok(false);
        }
        handle_http_stream(
            reader,
            write,
            home,
            Some(status.clone()),
            &LiveSessionRuntime::default(),
            None,
            HostGuard::Disabled,
        )
        .with_context(|| format!("legacy fixture health connection {ordinal}"))?;
        Ok(true)
    }

    #[test]
    fn legacy_pipe_fixture_serves_health_with_or_without_an_observed_empty_connection() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_owned(),
            socket: "coven-daemon-0123456789abcdef.sock".to_owned(),
            process_creation_time: None,
        };
        let request = b"GET /health HTTP/1.1\r\nHost: coven\r\nContent-Length: 0\r\n\r\n";
        for connections in [
            vec![request.as_slice(), request.as_slice()],
            vec![request.as_slice(), b"".as_slice(), request.as_slice()],
        ] {
            let mut served = 0;
            for (index, request) in connections.into_iter().enumerate() {
                let mut response = Vec::new();
                let handled = serve_legacy_pipe_fixture_connection(
                    request,
                    &mut response,
                    home.path(),
                    &status,
                    index + 1,
                )?;
                assert_eq!(handled, !request.is_empty(), "connection {}", index + 1);
                if handled {
                    served += 1;
                    let response = String::from_utf8(response)?;
                    assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
                    let (_, body) = response.split_once("\r\n\r\n").context("health body")?;
                    let health: serde_json::Value = serde_json::from_str(body)?;
                    assert_eq!(health["apiVersion"], "coven.daemon.v1");
                    assert_eq!(health["ok"], true);
                    assert_eq!(health["daemon"]["socket"], status.socket);
                } else {
                    assert!(response.is_empty());
                }
            }
            assert_eq!(served, 2);
        }
        Ok(())
    }

    #[test]
    fn legacy_pipe_fixture_does_not_treat_read_errors_or_malformed_requests_as_empty() -> Result<()>
    {
        struct FailedRead(std::io::ErrorKind);
        impl Read for FailedRead {
            fn read(&mut self, _buffer: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(self.0, "injected fixture read failure"))
            }
        }

        let home = tempfile::tempdir()?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_owned(),
            socket: "coven-daemon-0123456789abcdef.sock".to_owned(),
            process_creation_time: None,
        };
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::WouldBlock,
        ] {
            let mut response = Vec::new();
            let error = serve_legacy_pipe_fixture_connection(
                FailedRead(kind),
                &mut response,
                home.path(),
                &status,
                2,
            )
            .expect_err("read errors are not empty connections");
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .map(std::io::Error::kind),
                Some(kind)
            );
            assert!(response.is_empty());
        }
        let mut response = Vec::new();
        let error = serve_legacy_pipe_fixture_connection(
            b"invalid\r\n\r\n".as_slice(),
            &mut response,
            home.path(),
            &status,
            2,
        )
        .expect_err("nonempty malformed requests must reach the HTTP parser");
        assert!(format!("{error:#}").contains("missing HTTP path"));
        assert!(response.is_empty());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn discovers_same_profile_legacy_pipe_from_an_inherited_acl_status_file() -> Result<()> {
        run_legacy_pipe_fixture(false)
    }

    #[cfg(windows)]
    #[test]
    fn legacy_pipe_fixture_handles_an_observed_empty_connection_before_discovery() -> Result<()> {
        run_legacy_pipe_fixture(true)
    }

    #[cfg(windows)]
    fn run_legacy_pipe_fixture(observe_empty_connection: bool) -> Result<()> {
        use coven_client::{DaemonClient, DaemonEndpoint};
        use interprocess::{
            local_socket::{
                prelude::*, GenericNamespaced, ListenerNonblockingMode, ListenerOptions,
            },
            os::windows::local_socket::ListenerOptionsExt,
        };
        use std::{
            hash::{DefaultHasher, Hash, Hasher},
            os::windows::fs::OpenOptionsExt,
            sync::mpsc,
            thread,
        };

        // A harness hang guard, not a discovery/request deadline or timing assertion.
        const FIXTURE_GUARD: Duration = Duration::from_secs(30);
        let temp_dir = tempfile::tempdir()?;
        let mut hasher = DefaultHasher::new();
        temp_dir.path().to_string_lossy().hash(&mut hasher);
        let pipe_name = format!("coven-daemon-{:016x}.sock", hasher.finish());
        let name = pipe_name
            .clone()
            .to_ns_name::<GenericNamespaced>()
            .expect("legacy pipe name");
        let listener = ListenerOptions::new()
            .name(name)
            .security_descriptor(owner_only_pipe_security_descriptor()?)
            .create_sync()
            .expect("bind protected legacy pipe");
        listener.set_nonblocking(ListenerNonblockingMode::Accept)?;
        let status = DaemonStatus {
            pid: 12345,
            started_at: "2026-04-27T10:00:00Z".to_string(),
            socket: pipe_name,
            process_creation_time: None,
        };
        write_inherited_windows_status(temp_dir.path(), serde_json::to_vec(&status)?)?;

        let started = std::time::Instant::now();
        let trace = move |phase: &str, connection: usize| {
            eprintln!(
                "legacy_pipe_fixture phase={phase} connection={connection} elapsed_us={}",
                started.elapsed().as_micros()
            );
        };
        let (accepted_tx, accepted_rx) = mpsc::channel();
        let (discovered_tx, discovered_rx) = mpsc::channel();
        let (continue_tx, continue_rx) = mpsc::channel();
        thread::scope(|scope| -> Result<()> {
            // Only the bounded client runs in a worker. Closing the listener and
            // continuation channel below also unblocks it on server errors.
            let home = temp_dir.path();
            let client_status = &status;
            let client = scope.spawn(move || -> Result<_> {
                if observe_empty_connection {
                    let metadata = std::fs::OpenOptions::new()
                        .access_mode(windows_sys::Win32::Storage::FileSystem::READ_CONTROL)
                        .open(format!(r"\\.\pipe\{}", client_status.socket))
                        .context("open fixture metadata handle")?;
                    accepted_rx
                        .recv_timeout(FIXTURE_GUARD)
                        .context("wait for fixture metadata acceptance")?;
                    drop(metadata);
                }

                trace("client-discovery-begin", 0);
                let endpoint = DaemonEndpoint::discover(home)
                    .map_err(anyhow::Error::new)
                    .context("legacy fixture client discovery")?;
                anyhow::ensure!(
                    endpoint.is_owner_local(),
                    "discovery must remain owner-local"
                );
                trace("client-discovery-ready", 0);
                discovered_tx
                    .send(())
                    .context("signal completed discovery")?;
                continue_rx
                    .recv_timeout(FIXTURE_GUARD)
                    .context("wait for fixture caller-health release")?;
                trace("client-health-begin", 0);
                let health = DaemonClient::new(endpoint)
                    .health()
                    .map_err(anyhow::Error::new)
                    .context("legacy fixture caller health")?;
                trace("client-health-ready", 0);
                Ok(health)
            });

            let server_result = (|| -> Result<()> {
                let mut served = 0;
                let mut empty = 0;
                let mut accepted = 0;
                while served < 2 {
                    trace("accept-begin", accepted + 1);
                    let conn = loop {
                        anyhow::ensure!(
                            started.elapsed() < FIXTURE_GUARD,
                            "legacy fixture accept hang guard expired after {:?}",
                            started.elapsed()
                        );
                        match listener.accept() {
                            Ok(conn) => break conn,
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                                anyhow::ensure!(
                                    !client.is_finished(),
                                    "legacy fixture client exited after {served} health requests"
                                );
                                thread::yield_now();
                            }
                            Err(error) => {
                                return Err(error).context("accept legacy fixture connection")
                            }
                        }
                    };
                    accepted += 1;
                    trace("accept-ready", accepted);
                    accepted_tx.send(()).context("signal fixture acceptance")?;
                    if serve_legacy_pipe_fixture_connection(
                        &conn,
                        &conn,
                        temp_dir.path(),
                        &status,
                        accepted,
                    )? {
                        served += 1;
                        trace("health-handler-ready", accepted);
                        if served == 1 {
                            // Hold the first health stream until real discovery
                            // has closed its ACL-only handle, before accepting again.
                            discovered_rx
                                .recv_timeout(FIXTURE_GUARD)
                                .context("wait for discovery before the next accept")?;
                            trace("discovery-complete-before-next-accept", accepted);
                            continue_tx.send(()).context("release caller health")?;
                        }
                    } else {
                        empty += 1;
                        trace("observed-empty-connection", accepted);
                    }
                    drop(conn);
                    trace("connection-dropped", accepted);
                }
                assert_eq!(served, 2);
                assert_eq!(empty, usize::from(observe_empty_connection));
                assert_eq!(accepted, served + empty);
                Ok(())
            })();
            drop(listener);
            drop(continue_tx);
            drop(accepted_tx);
            let client_result = client
                .join()
                .map_err(|_| anyhow::anyhow!("legacy fixture client thread panicked"))
                .and_then(std::convert::identity);
            let health = match (server_result, client_result) {
                (Ok(()), result) => result?,
                (Err(server), Ok(_)) => return Err(server),
                (Err(server), Err(client)) => {
                    return Err(server)
                        .context(format!("legacy fixture client also failed: {client:#}"));
                }
            };
            assert_eq!(health.api_version, "coven.daemon.v1");
            Ok(())
        })
    }

    #[cfg(windows)]
    #[test]
    fn inherited_acl_status_rejects_cross_profile_and_arbitrary_pipe_redirection() -> Result<()> {
        use coven_client::DaemonEndpoint;
        use std::hash::{DefaultHasher, Hash, Hasher};

        let temp_dir = tempfile::tempdir()?;
        let other_home = temp_dir.path().join("other-profile");
        let mut hasher = DefaultHasher::new();
        other_home.to_string_lossy().hash(&mut hasher);
        let other_profile_pipe = format!("coven-daemon-{:016x}.sock", hasher.finish());

        for redirected in [other_profile_pipe.as_str(), "other-daemon.sock"] {
            let status = DaemonStatus {
                pid: 12345,
                started_at: "2026-04-27T10:00:00Z".to_string(),
                socket: redirected.to_owned(),
                process_creation_time: None,
            };
            std::fs::write(
                daemon_status_path(temp_dir.path()),
                serde_json::to_vec(&status)?,
            )?;

            assert!(
                DaemonEndpoint::discover(temp_dir.path()).is_err(),
                "inherited status redirected discovery to {redirected}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_guard_removes_socket_and_status_on_drop() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let socket_path = daemon_socket_path(temp_dir.path());
        let status_path = daemon_status_path(temp_dir.path());
        std::fs::write(&socket_path, b"")?;
        std::fs::write(
            &status_path,
            serde_json::to_string(&DaemonStatus {
                pid: 42,
                started_at: "2026-06-14T00:00:00Z".to_string(),
                socket: socket_path.to_string_lossy().into_owned(),
                process_creation_time: None,
            })?,
        )?;
        assert!(socket_path.exists());
        assert!(status_path.exists());

        {
            let _guard = ShutdownGuard {
                socket_path: socket_path.clone(),
                status_path: status_path.clone(),
                pid: 42,
            };
            // Files are still present while the guard is alive.
            assert!(socket_path.exists());
            assert!(status_path.exists());
        }

        // Drop fires when the guard scope ends → both paths must be gone, even
        // if the daemon process is exiting via a propagated error or a panic.
        assert!(!socket_path.exists(), "socket file must be removed on Drop");
        assert!(!status_path.exists(), "status file must be removed on Drop");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_guard_drop_is_idempotent_when_files_already_missing() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let socket_path = daemon_socket_path(temp_dir.path());
        let status_path = daemon_status_path(temp_dir.path());
        // Files do not exist yet. Dropping the guard must not panic — the
        // daemon may have failed before bind_api_socket succeeded.
        let _guard = ShutdownGuard {
            socket_path,
            status_path,
            pid: 42,
        };
    }

    #[cfg(unix)]
    #[test]
    fn shutdown_guard_preserves_socket_and_status_for_newer_daemon() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let socket_path = daemon_socket_path(temp_dir.path());
        let status_path = daemon_status_path(temp_dir.path());
        std::fs::write(&socket_path, b"newer daemon socket")?;
        std::fs::write(
            &status_path,
            serde_json::to_string(&DaemonStatus {
                pid: 100,
                started_at: "2026-06-14T00:01:00Z".to_string(),
                socket: socket_path.to_string_lossy().into_owned(),
                process_creation_time: None,
            })?,
        )?;

        {
            let _guard = ShutdownGuard {
                socket_path: socket_path.clone(),
                status_path: status_path.clone(),
                pid: 42,
            };
        }

        assert!(
            socket_path.exists(),
            "an older daemon must not remove a newer daemon socket on shutdown"
        );
        assert!(
            status_path.exists(),
            "an older daemon must not remove newer daemon status on shutdown"
        );
        Ok(())
    }

    #[test]
    fn startup_budget_distinguishes_parent_cost_from_child_store_elapsed() {
        let start = Instant::now();
        let deadline = LifecycleOperation::Start
            .deadline_at(start)
            .expect("startup deadline");
        // Synthetic timelines, not measurements of Windows or an E2E reproduction.
        // The same child store duration can fit or exhaust the parent's deadline.
        for (preparation_ms, launch_ms, expected_before, expected_after, fits) in [
            (50, 10, 4950, 4940, true),
            (4500, 10, 500, 490, false),
            (50, 4460, 4950, 490, false),
        ] {
            let before = start + Duration::from_millis(preparation_ms);
            let after = before + Duration::from_millis(launch_ms);
            assert_eq!(
                format_startup_budget(StartupSpawnPhase::Before, deadline, before),
                format!("startup_budget phase=before-spawn remaining_ms={expected_before}")
            );
            assert_eq!(
                format_startup_budget(StartupSpawnPhase::After, deadline, after),
                format!("startup_budget phase=after-spawn remaining_ms={expected_after}")
            );
            // This fixture puts child store entry after launch returns. Real child
            // execution can overlap launch; neither budget sample locates store entry.
            let store_begin = after + Duration::from_millis(20);
            let store_end = store_begin + Duration::from_millis(600);
            assert_eq!(
                store_end.duration_since(store_begin),
                Duration::from_millis(600)
            );
            assert_eq!(
                deadline
                    .remaining_at(store_end, "waiting for Coven daemon startup health")
                    .is_ok(),
                fits
            );
        }
    }

    #[test]
    fn startup_budget_is_not_renewed_between_launch_and_readiness() -> Result<()> {
        struct BudgetCheckingStart {
            expected: LifecycleDeadline,
            launches: std::cell::Cell<usize>,
            waits: std::cell::Cell<usize>,
        }

        impl DaemonStartController for BudgetCheckingStart {
            fn start_background_server(
                &self,
                coven_home: &Path,
                _current_exe: &Path,
                started_at: String,
            ) -> Result<DaemonStatus> {
                self.launches.set(self.launches.get() + 1);
                Ok(DaemonStatus {
                    pid: 54321,
                    started_at,
                    socket: test_daemon_status_socket(coven_home),
                    process_creation_time: None,
                })
            }

            fn wait_for_running_daemon(
                &self,
                _coven_home: &Path,
                _status: &DaemonStatus,
                deadline: LifecycleDeadline,
            ) -> Result<Option<DaemonStatus>> {
                self.waits.set(self.waits.get() + 1);
                assert_eq!(deadline.instant, self.expected.instant);
                // Advance only the observation, never sleep or renew the deadline.
                deadline.remaining_at(
                    self.expected.instant,
                    "waiting for Coven daemon startup health",
                )?;
                anyhow::bail!("expired startup budget was accepted")
            }
        }

        for restart in [false, true] {
            let home = tempfile::tempdir()?;
            // Hang guard for real filesystem preparation, not a promptness assertion.
            // Expiry itself is exercised at an exact synthetic instant above.
            let deadline = LifecycleDeadline::after(Duration::from_secs(3600))?;
            let start = BudgetCheckingStart {
                expected: deadline,
                launches: std::cell::Cell::new(0),
                waits: std::cell::Cell::new(0),
            };
            let stop = RecoveringLifecycleStopController {
                recovered: None,
                authenticated: false,
                stopped: std::sync::Arc::default(),
            };
            let result = if restart {
                restart_background_server_with_controllers_until(
                    home.path(),
                    Path::new("coven"),
                    "synthetic-start".to_owned(),
                    &stop,
                    &start,
                    deadline,
                )
                .map(|(_, status)| status)
            } else {
                ensure_background_server_with_controllers_until(
                    home.path(),
                    Path::new("coven"),
                    "synthetic-start".to_owned(),
                    &stop,
                    &start,
                    deadline,
                )
            };
            assert_eq!(
                result
                    .expect_err("readiness deadline must propagate")
                    .to_string(),
                "timed out waiting for Coven daemon startup health"
            );
            assert_eq!(start.launches.get(), 1);
            assert_eq!(start.waits.get(), 1);
            assert_eq!(read_status(home.path())?, None);
        }
        Ok(())
    }

    #[test]
    fn startup_budget_observation_clamps_expired_deadlines_without_waiting() {
        let now = Instant::now();
        let deadline = LifecycleDeadline::from_instant(now + Duration::from_millis(250));
        assert_eq!(
            format_startup_budget(StartupSpawnPhase::Before, deadline, now),
            "startup_budget phase=before-spawn remaining_ms=250"
        );
        for observed in [
            deadline.instant,
            deadline.instant + Duration::from_millis(1),
        ] {
            assert_eq!(
                format_startup_budget(StartupSpawnPhase::After, deadline, observed),
                "startup_budget phase=after-spawn remaining_ms=0"
            );
        }
        assert_eq!(
            format_startup_budget(
                StartupSpawnPhase::After,
                deadline,
                now + Duration::from_millis(75)
            ),
            "startup_budget phase=after-spawn remaining_ms=175"
        );
    }

    fn run_startup_diagnostic_subprocess(test_name: &str) -> Result<bool> {
        const CHILD_ENV: &str = "COVEN_TEST_STARTUP_DIAGNOSTIC_CHILD";
        if std::env::var_os(CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new(test_name)) {
            return Ok(false);
        }
        // A stalled log must not hold the process-global mutex for other tests.
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test_name, "--nocapture"])
            .env(CHILD_ENV, test_name)
            .output()?;
        assert!(
            output.status.success(),
            "isolated startup diagnostic test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(true)
    }

    #[cfg(unix)]
    #[test]
    fn startup_budget_observation_does_not_wait_for_a_fifo_reader() -> Result<()> {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;

        if run_startup_diagnostic_subprocess(
            "daemon::tests::startup_budget_observation_does_not_wait_for_a_fifo_reader",
        )? {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let fifo = daemon_recovery_log_path(home.path());
        let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let worker_home = home.path().to_path_buf();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            let result = start_with_budget_observation(
                &FakeStartController {
                    started: std::sync::Arc::default(),
                    running_after_start: true,
                },
                &worker_home,
                Path::new("coven"),
                "synthetic-start".to_owned(),
                LifecycleDeadline::from_instant(started + DAEMON_LIFECYCLE_TIMEOUT),
            );
            let _ = finished_tx.send(result);
        });
        // A hang guard, not extra lifecycle budget. Release a regressed blocking
        // open before asserting so no worker or global log lock is stranded.
        let completion = finished_rx.recv_timeout(Duration::from_secs(10));
        let returned_without_reader = completion.is_ok();
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)?;
        let result = match completion {
            Ok(result) => result,
            Err(_) => finished_rx.recv_timeout(Duration::from_secs(10))?,
        };
        worker.join().expect("startup worker panicked");
        drop(reader);
        assert!(
            returned_without_reader,
            "startup diagnostics waited for a FIFO reader; elapsed={:?}",
            started.elapsed()
        );
        assert_eq!(result?.pid, 54321);
        Ok(())
    }

    #[test]
    fn startup_budget_observation_bounds_log_lock_contention() -> Result<()> {
        if run_startup_diagnostic_subprocess(
            "daemon::tests::startup_budget_observation_bounds_log_lock_contention",
        )? {
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let guard = recovery_log_lock().lock().unwrap();
        let worker_home = home.path().to_path_buf();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let started = Instant::now();
        let worker = std::thread::spawn(move || {
            let result = start_with_budget_observation(
                &FakeStartController {
                    started: std::sync::Arc::default(),
                    running_after_start: true,
                },
                &worker_home,
                Path::new("coven"),
                "synthetic-start".to_owned(),
                LifecycleDeadline::from_instant(started + Duration::from_millis(200)),
            );
            let _ = finished_tx.send(result);
        });
        // The lock cannot become available before this observation; the large
        // timeout only bounds a regression and leaves room for runner load.
        let completion = finished_rx.recv_timeout(Duration::from_secs(10));
        let returned_with_lock_held = completion.is_ok();
        drop(guard);
        let result = match completion {
            Ok(result) => result,
            Err(_) => finished_rx.recv_timeout(Duration::from_secs(10))?,
        };
        worker.join().expect("startup worker panicked");
        assert!(
            returned_with_lock_held,
            "startup diagnostics waited for the log lock; elapsed={:?}",
            started.elapsed()
        );
        assert!(result
            .expect_err("the original diagnostic budget must expire")
            .to_string()
            .contains("timed out recording startup budget observations"));
        Ok(())
    }

    #[test]
    fn startup_checkpoint_observer_separates_prior_append_cost_without_extra_writes() {
        let started = Instant::now();
        let clock = std::cell::Cell::new(started);
        let mut observer = StartupCheckpointObserver::new(started);
        let mut records = Vec::new();
        for (phase, work_ms, append_ms) in [
            (StartupCheckpoint::StoreInitializeBegin, 100, 5000),
            (StartupCheckpoint::StoreInitializeEnd, 8, 17),
            (StartupCheckpoint::DaemonStoreEnd, 12, 7),
        ] {
            clock.set(clock.get() + Duration::from_millis(work_ms));
            observer.append_with(
                phase,
                || clock.get(),
                |record| {
                    records.push(record.to_owned());
                    clock.set(clock.get() + Duration::from_millis(append_ms));
                },
            );
        }
        assert_eq!(
            records,
            [
                "startup_checkpoint phase=store-initialize-begin elapsed_ms=100 prior_observer_ms=0 interval_us=100000",
                "startup_checkpoint phase=store-initialize-end elapsed_ms=5108 prior_observer_ms=5000 interval_us=8000",
                "startup_checkpoint phase=daemon-store-end elapsed_ms=5137 prior_observer_ms=5017 interval_us=12000",
            ]
        );
        // The last line cannot report the cost of its own still-in-progress append.
        assert_eq!(clock.get(), started + Duration::from_millis(5144));

        // The same legacy elapsed values can instead come from work outside logging.
        let mut other_observer = StartupCheckpointObserver::new(started);
        let mut other_records = Vec::new();
        for (phase, elapsed_ms) in [
            (StartupCheckpoint::StoreInitializeBegin, 100),
            (StartupCheckpoint::StoreInitializeEnd, 5108),
            (StartupCheckpoint::DaemonStoreEnd, 5137),
        ] {
            other_observer.append_with(
                phase,
                || started + Duration::from_millis(elapsed_ms),
                |record| other_records.push(record.to_owned()),
            );
        }
        for ((record, other_record), interval_us) in records
            .iter()
            .zip(&other_records)
            .zip([100000, 5008000, 29000])
        {
            assert_eq!(
                record.split_once(" prior_observer_ms=").unwrap().0,
                other_record.split_once(" prior_observer_ms=").unwrap().0
            );
            assert!(
                other_record.ends_with(&format!("prior_observer_ms=0 interval_us={interval_us}"))
            );
        }
    }

    #[test]
    fn startup_keeps_initialization_connection_open_through_snapshot_setup() -> Result<()> {
        let home = tempfile::tempdir()?;
        let wal = home.path().join("coven.sqlite3-wal");
        let mut observed = 0;
        let mut retained = |phase: StartupCheckpoint| {
            if matches!(
                phase,
                StartupCheckpoint::StoreInitializeEnd | StartupCheckpoint::StoreCloseBegin
            ) {
                observed += 1;
                assert!(
                    wal.exists(),
                    "daemon startup closed and checkpointed initialization before snapshot setup"
                );
                assert!(
                    std::fs::metadata(&wal).unwrap().len() > 32,
                    "daemon startup reopened an empty WAL instead of retaining initialization"
                );
            }
        };
        let conn = initialize_daemon_store_with_observer(home.path(), &mut retained)?;
        close_startup_store(conn, &mut retained)?;
        assert_eq!(
            observed, 2,
            "both live-connection boundaries must be observed"
        );
        assert!(
            !wal.exists(),
            "startup's final close must retain normal WAL cleanup"
        );
        Ok(())
    }

    #[test]
    fn startup_store_closes_after_readiness_without_blocking_its_caller() -> Result<()> {
        let home = tempfile::tempdir()?;
        let wal = home.path().join("coven.sqlite3-wal");
        let log = daemon_recovery_log_path(home.path());
        let phases = || -> Vec<String> {
            std::fs::read_to_string(&log)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| line.split_once("startup_checkpoint phase="))
                .map(|(_, rest)| rest.split(' ').next().unwrap_or_default().to_owned())
                .collect()
        };
        let store = initialize_daemon_store(home.path())?;
        assert!(
            wal.exists(),
            "initialization was checkpointed before readiness"
        );
        assert_eq!(
            phases().last().map(String::as_str),
            Some("storage-health-returned")
        );

        // Hold the close at its start, as a slow checkpoint would. A close on
        // the caller's thread blocks this call until release; the readiness
        // path must get its thread back first.
        let (release, held) = std::sync::mpsc::channel::<()>();
        let (closed, done) = std::sync::mpsc::channel();
        let (returned, caller) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            store.close_after_readiness_with(move || {
                let _ = held.recv();
                let _ = closed.send(());
            });
            let _ = returned.send(());
        });
        // Hang guard only: the old synchronous close never returns while held.
        caller
            .recv_timeout(Duration::from_secs(60))
            .context("closing the startup store after readiness blocked its caller")?;
        let path = home.path().join("coven.sqlite3");
        let held_size = std::fs::metadata(&path)?.len();
        let (page_size, page_count) = {
            let reader = crate::store::open_initialized_store(&path)?;
            let page_size: i64 = reader.query_row("PRAGMA page_size", [], |row| row.get(0))?;
            let page_count: i64 = reader.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            (page_size, page_count)
        };
        assert!(
            held_size < u64::try_from(page_size * page_count)?,
            "the held close checkpointed anyway: {held_size} bytes"
        );
        assert!(!phases().iter().any(|phase| phase == "store-close-begin"));

        release.send(()).expect("close thread waits for release");
        done.recv_timeout(Duration::from_secs(60))
            .context("released startup store close did not run")?;
        // Wait for the close itself, which the hook only precedes.
        let deadline = Instant::now() + Duration::from_secs(60);
        while !phases().iter().any(|phase| phase == "daemon-store-end") {
            assert!(
                Instant::now() < deadline,
                "startup store close never finished: {:?}",
                phases()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let tail = phases();
        assert_eq!(
            tail[tail.len() - 2..],
            ["store-close-begin", "daemon-store-end"]
        );
        assert!(
            !wal.exists(),
            "the last connection's close must still checkpoint and remove the WAL"
        );
        Ok(())
    }

    #[test]
    fn startup_close_checkpoints_initialization_while_other_connections_are_open() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join("coven.sqlite3");
        let store = initialize_daemon_store(home.path())?;
        // A request connection open across the close, as after readiness.
        let request = crate::store::open_initialized_store(&path)?;
        let before = std::fs::metadata(&path)?.len();
        store.close()?;
        let after = std::fs::metadata(&path)?.len();
        let page_size: i64 = request.query_row("PRAGMA page_size", [], |row| row.get(0))?;
        let page_count: i64 = request.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        let full = u64::try_from(page_size * page_count)?;
        // Initialization commits to the WAL, so the main file starts short of
        // the schema; the close's checkpoint backfills every page into it.
        assert!(
            before < full,
            "initialization was already checkpointed: {before} bytes"
        );
        assert_eq!(after, full, "main file was not backfilled");
        drop(request);
        Ok(())
    }

    #[test]
    fn a_startup_wal_past_the_ward_audit_limit_closes_before_serving() -> Result<()> {
        let home = tempfile::tempdir()?;
        let mut store = initialize_daemon_store(home.path())?;
        assert_eq!(
            store.wal_limit_bytes,
            crate::store::WARD_AUDIT_WAL_LIMIT_BYTES
        );
        // Any initialization WAL exceeds a one-byte limit.
        store.wal_limit_bytes = 1;
        store.close_after_readiness_with(|| {});
        // No thread to wait for: the close completed before this returned.
        let log = std::fs::read_to_string(daemon_recovery_log_path(home.path()))?;
        let phases: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("startup_checkpoint phase="))
            .map(|(_, rest)| rest.split(' ').next().unwrap_or_default())
            .collect();
        assert_eq!(
            phases[phases.len() - 2..],
            ["store-close-begin", "daemon-store-end"]
        );
        assert!(!home.path().join("coven.sqlite3-wal").exists());
        Ok(())
    }

    #[test]
    fn a_dropped_startup_store_still_closes_with_its_checkpoints() -> Result<()> {
        let home = tempfile::tempdir()?;
        drop(initialize_daemon_store(home.path())?);
        let log = std::fs::read_to_string(daemon_recovery_log_path(home.path()))?;
        let tail: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("startup_checkpoint phase="))
            .map(|(_, rest)| rest.split(' ').next().unwrap_or_default())
            .collect();
        assert_eq!(
            tail[tail.len() - 2..],
            ["store-close-begin", "daemon-store-end"]
        );
        assert!(!home.path().join("coven.sqlite3-wal").exists());
        Ok(())
    }

    #[test]
    fn startup_checkpoints_report_fixed_phases_and_monotonic_elapsed() -> Result<()> {
        let home = tempfile::tempdir()?;
        initialize_daemon_store(home.path())?.close()?;
        let log = std::fs::read_to_string(daemon_recovery_log_path(home.path()))?;
        let checkpoints: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("startup_checkpoint "))
            .map(|(_, checkpoint)| checkpoint)
            .collect();
        let mut previous = 0;
        let mut previous_observer = 0;
        let phases = [
            "daemon-store-begin",
            "store-initialize-begin",
            "store-connection-opened",
            "store-connection-configured",
            "store-ward-classified",
            "store-ward-complete",
            "store-runtime-failure-class-complete",
            "store-runtime-complete",
            "store-main-lock-acquired",
            "store-main-schema-complete",
            "store-commit-complete",
            "store-initialize-end",
            "hub-identity-ready",
            "hub-status-returned",
            "storage-health-returned",
            "store-close-begin",
            "daemon-store-end",
        ];
        assert_eq!(checkpoints.len(), phases.len());
        for (checkpoint, phase) in checkpoints.iter().zip(phases) {
            let elapsed = checkpoint
                .strip_prefix(&format!("phase={phase} elapsed_ms="))
                .context("unexpected checkpoint fields")?;
            let (elapsed, observer) = elapsed
                .split_once(" prior_observer_ms=")
                .context("missing checkpoint observer accounting")?;
            let (observer, interval) = observer
                .split_once(" interval_us=")
                .context("missing checkpoint interval")?;
            let elapsed = elapsed.parse::<u128>()?;
            let observer = observer.parse::<u128>()?;
            let interval = interval.parse::<u128>()?;
            assert!(elapsed >= previous);
            assert!(observer >= previous_observer && observer <= elapsed);
            assert!(interval <= elapsed * 1000 + 999);
            previous = elapsed;
            previous_observer = observer;
        }
        Ok(())
    }

    #[test]
    fn startup_checkpoints_stop_after_unsupported_ward_classification() -> Result<()> {
        let home = tempfile::tempdir()?;
        let conn = rusqlite::Connection::open(home.path().join("coven.sqlite3"))?;
        conn.execute_batch("CREATE TABLE ward_audit (synthetic_unknown TEXT)")?;
        conn.close().map_err(|(_, error)| error)?;
        let mut phases = Vec::new();
        let error = initialize_daemon_store_with_observer(home.path(), |phase| {
            phases.push(phase.label());
        })
        .unwrap_err();
        assert!(error.to_string().contains("unsupported ward_audit schema"));
        assert_eq!(
            phases,
            [
                "daemon-store-begin",
                "store-initialize-begin",
                "store-connection-opened",
                "store-connection-configured",
                "store-ward-classified",
            ]
        );
        assert!(!daemon_status_path(home.path()).exists());
        Ok(())
    }

    #[test]
    fn startup_checkpoints_report_status_completion_only_after_success() -> Result<()> {
        for fail_publication in [false, true] {
            let home = tempfile::tempdir()?;
            let status = DaemonStatus {
                pid: 12345,
                started_at: "2026-04-27T10:00:00Z".to_owned(),
                socket: test_daemon_status_socket(home.path()),
                process_creation_time: None,
            };
            if fail_publication {
                std::fs::create_dir(daemon_status_path(home.path()))?;
            }
            let result = write_startup_status(home.path(), &status);
            assert_eq!(result.is_err(), fail_publication);
            let log = std::fs::read_to_string(daemon_recovery_log_path(home.path()))?;
            let phases = ["status-publication-begin", "status-publication-end"];
            let entries: Vec<_> = log.lines().collect();
            assert_eq!(entries.len(), if fail_publication { 1 } else { 2 });
            let mut previous = 0;
            let mut previous_observer = 0;
            for (entry, phase) in entries.iter().zip(phases) {
                let (_, elapsed) = entry
                    .split_once(&format!("startup_checkpoint phase={phase} elapsed_ms="))
                    .context("unexpected status checkpoint")?;
                let (elapsed, observer) = elapsed
                    .split_once(" prior_observer_ms=")
                    .context("missing status checkpoint observer accounting")?;
                let (observer, interval) = observer
                    .split_once(" interval_us=")
                    .context("missing status checkpoint interval")?;
                let elapsed = elapsed.parse::<u128>()?;
                let observer = observer.parse::<u128>()?;
                let interval = interval.parse::<u128>()?;
                assert!(elapsed >= previous);
                assert!(observer >= previous_observer && observer <= elapsed);
                assert!(interval <= elapsed * 1000 + 999);
                previous = elapsed;
                previous_observer = observer;
            }
        }
        Ok(())
    }

    #[test]
    fn startup_checkpoints_remain_advisory_when_log_cannot_be_opened() -> Result<()> {
        let home = tempfile::tempdir()?;
        std::fs::create_dir(daemon_recovery_log_path(home.path()))?;
        initialize_daemon_store(home.path())?.close()?;
        assert!(home.path().join("coven.sqlite3").is_file());
        Ok(())
    }

    #[test]
    fn append_daemon_recovery_log_creates_and_appends() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        append_daemon_recovery_log(temp_dir.path(), "first event");
        append_daemon_recovery_log(temp_dir.path(), "second event");
        let log = std::fs::read_to_string(daemon_recovery_log_path(temp_dir.path()))?;
        let mut entries = log.split_inclusive('\n');
        for expected in ["first event", "second event"] {
            let entry = entries.next().expect("expected recovery log entry");
            assert!(
                entry.starts_with('['),
                "entry should start with a timestamp"
            );
            let (_, message) = entry
                .split_once("] ")
                .expect("entry should separate timestamp and message");
            assert_eq!(message, format!("{expected}\n"));
        }
        assert!(entries.next().is_none(), "unexpected recovery log entry");
        Ok(())
    }

    #[test]
    fn append_daemon_recovery_log_truncates_oversized_ascii_entry() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let message = "x".repeat(DAEMON_RECOVERY_LOG_MAX_BYTES as usize + 1024);

        append_daemon_recovery_log(temp_dir.path(), &message);

        let log = std::fs::read(daemon_recovery_log_path(temp_dir.path()))?;
        assert!(
            log.len() <= DAEMON_RECOVERY_LOG_MAX_BYTES as usize,
            "active recovery log exceeded its byte bound: {}",
            log.len()
        );
        assert!(
            log.ends_with(b"... [truncated]\n"),
            "oversized entry should end with a truncation marker"
        );
        Ok(())
    }

    #[test]
    fn append_daemon_recovery_log_truncates_multibyte_entry_on_char_boundary() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let message = "🧙".repeat(DAEMON_RECOVERY_LOG_MAX_BYTES as usize / "🧙".len() + 1024);

        append_daemon_recovery_log(temp_dir.path(), &message);

        let log = std::fs::read_to_string(daemon_recovery_log_path(temp_dir.path()))?;
        assert!(log.len() <= DAEMON_RECOVERY_LOG_MAX_BYTES as usize);
        assert!(log.ends_with("... [truncated]\n"));
        Ok(())
    }

    #[test]
    fn maintenance_failures_below_watermark_log_without_creating_store() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;

        record_store_maintenance_failure_with_free_disk_check(
            temp_dir.path(),
            "store maintenance pass failed: failed to read /private/home",
            Ok(crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES - 1),
        );

        let log = std::fs::read_to_string(daemon_recovery_log_path(temp_dir.path()))?;
        assert!(log.contains("store maintenance pass failed"));
        assert!(!temp_dir.path().join("coven.sqlite3").exists());
        let health = crate::store::cached_storage_health_with_free_disk(
            temp_dir.path(),
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES - 1,
            None,
        )?;
        // Live low disk outranks the degraded snapshot, and the degraded
        // reason is still reported alongside the critical status.
        assert_eq!(health.status, "critical");
        assert!(health.maintenance_blocked);
        assert_eq!(
            health.free_disk_bytes,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES - 1
        );
        assert_eq!(
            health.last_maintenance_error.as_deref(),
            Some("storage health unavailable")
        );
        Ok(())
    }

    #[test]
    fn blocked_maintenance_report_skips_store_refresh() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let report = crate::store::ScheduledMaintenanceReport {
            raw_artifacts_pruned: 0,
            events_pruned: 0,
            checkpoint_ran: false,
            blocked_by_free_disk: true,
        };

        refresh_storage_health_after_maintenance(temp_dir.path(), &report);

        for file_name in ["coven.sqlite3", "coven.sqlite3-wal", "coven.sqlite3-shm"] {
            assert!(
                !temp_dir.path().join(file_name).exists(),
                "blocked maintenance must not create {file_name}"
            );
        }
        Ok(())
    }

    #[test]
    fn maintenance_failure_preserves_last_good_health_until_successful_refresh() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let home = temp_dir.path();
        let store_path = home.join("coven.sqlite3");
        let conn = crate::store::open_store(&store_path)?;
        for (key, value) in [
            ("maintenance_last_prune_at", "2026-08-05T12:00:00Z"),
            ("maintenance_last_checkpoint_at", "2026-08-05T12:01:00Z"),
        ] {
            conn.execute(
                "INSERT INTO store_meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                rusqlite::params![key, value],
            )?;
        }
        let writer = crate::event_writer::EventWriterHealth {
            state: "pressured".to_string(),
            queued_events: 7,
            queued_bytes: 8192,
            capacity_bytes: 2 * 1024 * 1024,
            dropped_output_events: 1,
            dropped_output_bytes: 512,
            connection_opens: 1,
            transactions: 3,
            committed_events: 12,
            last_error: None,
        };
        crate::store::refresh_storage_health_snapshot_from_connection_with_free_disk(
            home,
            &conn,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
            Some(&writer),
        )?;
        let before = crate::store::cached_storage_health_with_free_disk(
            home,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
            Some(&writer),
        )?;
        drop(conn);

        record_store_maintenance_failure_with_free_disk_check(
            home,
            "store maintenance pass failed: failed to read /private/home",
            Ok(crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES),
        );

        let degraded = crate::store::cached_storage_health_with_free_disk(
            home,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
            None,
        )?;
        assert_eq!(degraded.status, "degraded");
        // File sizes are sampled live; closing the retained initialization
        // connection checkpoints WAL without refreshing cached maintenance data.
        assert_eq!(
            degraded.database_bytes,
            std::fs::metadata(&store_path)?.len()
        );
        assert_eq!(degraded.last_prune_at, before.last_prune_at);
        assert_eq!(degraded.last_checkpoint_at, before.last_checkpoint_at);
        assert_eq!(degraded.writer_backlog_events, 7);
        assert_eq!(degraded.writer_backlog_bytes, 8192);
        assert_eq!(
            degraded.last_maintenance_error.as_deref(),
            Some("maintenance pass failed")
        );

        crate::store::run_scheduled_maintenance(home, "2026-08-05T12:02:00Z")?;
        let conn = crate::store::open_initialized_store(&store_path)?;
        crate::store::refresh_storage_health_snapshot_from_connection_with_free_disk(
            home,
            &conn,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
            None,
        )?;
        let recovered = crate::store::cached_storage_health_with_free_disk(
            home,
            crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
            None,
        )?;
        assert_ne!(recovered.status, "degraded");
        assert!(recovered.last_maintenance_error.is_none());
        Ok(())
    }

    #[test]
    fn recovery_log_rotation_keeps_a_bounded_history() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let path = daemon_recovery_log_path(temp_dir.path());
        std::fs::write(&path, "12345678")?;

        rotate_recovery_log(&path, 4, 10, 2);
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(format!("{}.1", path.display()))?,
            "12345678"
        );

        std::fs::write(&path, "abcdefgh")?;
        rotate_recovery_log(&path, 4, 10, 2);
        assert_eq!(
            std::fs::read_to_string(format!("{}.1", path.display()))?,
            "abcdefgh"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.2", path.display()))?,
            "12345678"
        );

        // A partial prior rotation can leave an older archive without its
        // newer neighbor. Keep the surviving history rather than deleting it
        // merely because there is no source to shift into its slot.
        std::fs::remove_file(format!("{}.1", path.display()))?;
        std::fs::write(&path, "ijklmnop")?;
        rotate_recovery_log(&path, 4, 10, 2);
        assert_eq!(
            std::fs::read_to_string(format!("{}.1", path.display()))?,
            "ijklmnop"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{}.2", path.display()))?,
            "12345678"
        );
        Ok(())
    }

    /// Regression test for OpenCoven/coven#197: a single malformed local
    /// request used to bring down the daemon because `serve_forever` used `?`
    /// on `serve_next_connection`, propagating per-connection errors all the
    /// way out and leaving the socket file orphaned. The fix turns the loop
    /// into log-and-continue. This test pins that contract by feeding the
    /// loop body a deliberately invalid request followed by a valid one and
    /// asserting both that the socket stays bound and the second request
    /// gets a real response.
    #[cfg(unix)]
    #[test]
    fn unix_serve_loop_isolates_per_connection_errors() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::thread;

        let temp_dir = tempfile::tempdir()?;
        let listener = bind_api_socket(temp_dir.path())?;
        // Use a short accept timeout so the loop can poll the stop flag — we
        // don't want this test to hang the suite if the loop never exits.
        listener.set_nonblocking(false)?;
        let home = temp_dir.path().to_path_buf();
        let status = DaemonStatus {
            pid: std::process::id(),
            started_at: "2026-06-08T00:00:00Z".to_string(),
            socket: daemon_socket_path(temp_dir.path())
                .to_string_lossy()
                .into_owned(),
            process_creation_time: None,
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);

        let server = thread::spawn(move || {
            let runtime = LiveSessionRuntime::default();
            // Mirror the post-fix serve_forever loop body exactly: per-
            // connection errors must NOT exit the loop. A wakeup connection
            // from the test harness at the end unblocks the final accept().
            while !stop_thread.load(Ordering::SeqCst) {
                match serve_next_connection(&listener, &home, Some(status.clone()), &runtime) {
                    Ok(()) => {}
                    Err(error) => {
                        // This is the post-fix behavior. Pre-fix code would
                        // `?` here and exit the thread.
                        let _ = error;
                    }
                }
            }
        });

        // First, send a deliberately malformed request. The handler bails on
        // "empty API request" / parse errors; pre-fix this killed the daemon.
        let mut bad = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
        bad.write_all(b"not http\r\n\r\n")?;
        finish_daemon_request(&bad)?;
        let mut bad_response = String::new();
        let _ = bad.read_to_string(&mut bad_response);

        // Now send a well-formed health probe. If the loop swallowed the
        // earlier error correctly, this must succeed and the socket file must
        // still exist on disk.
        let mut good = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
        good.write_all(b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n")?;
        finish_daemon_request(&good)?;
        let mut good_response = String::new();
        good.read_to_string(&mut good_response)?;

        stop.store(true, Ordering::SeqCst);
        // Trigger one more accept so the loop wakes and observes the stop
        // flag, then joins cleanly. The unsolicited probe response is
        // ignored.
        let _ = UnixStream::connect(daemon_socket_path(temp_dir.path()));
        server.join().expect("server thread should not panic");

        assert!(
            good_response.starts_with("HTTP/1.1 200 OK"),
            "daemon must still respond to a valid request after a malformed one; got: {good_response}"
        );
        assert!(
            daemon_socket_path(temp_dir.path()).exists(),
            "socket file should still exist while the loop is running"
        );
        Ok(())
    }

    /// coven#1641: the daemon answers and closes without waiting for the
    /// client's half-close. With that order made explicit, macOS fails a raw
    /// `shutdown(Write)` with ENOTCONN although the whole response is queued.
    /// Finishing the request must accept the order and keep the response.
    #[cfg(unix)]
    #[test]
    fn finishing_a_request_after_the_daemon_answered_and_closed_keeps_the_response() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let request = b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n";
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (mut client, mut daemon) = UnixStream::pair()?;
        client.write_all(request)?;
        let mut received = vec![0; request.len()];
        daemon.read_exact(&mut received)?;
        assert_eq!(received, request);
        daemon.write_all(response.as_bytes())?;
        drop(daemon);

        finish_daemon_request(&client)?;
        let mut read = String::new();
        client.read_to_string(&mut read)?;
        assert_eq!(read, response);
        Ok(())
    }

    /// Accepting that order must not turn a daemon that closed without
    /// answering into a success: the response read finds nothing, and the
    /// CLI's status parser refuses it.
    #[cfg(unix)]
    #[test]
    fn finishing_a_request_after_the_daemon_closed_unanswered_yields_no_response() -> Result<()> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        let request = b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n";
        let (mut client, mut daemon) = UnixStream::pair()?;
        client.write_all(request)?;
        let mut received = vec![0; request.len()];
        daemon.read_exact(&mut received)?;
        drop(daemon);

        finish_daemon_request(&client)?;
        let mut read = String::new();
        client.read_to_string(&mut read)?;
        assert!(
            read.is_empty(),
            "an unanswered request has no response: {read:?}"
        );
        assert!(crate::parse_http_status(&read).is_err());
        Ok(())
    }

    #[test]
    fn the_live_runtime_refuses_a_projection_that_pins_no_envelope() -> Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let runtime = LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf());
        assert!(runtime.accepts_automation_authority_projection());
        // The contract's fixture binding pins a runtime descriptor that is not
        // one of Coven's envelopes.
        let extension: crate::automations::contract::authority::AutomationAuthorityExtension =
            serde_json::from_value(
                crate::automations::contract::authority::test_support::authority_extensions_value()
                    [crate::automations::contract::authority::AUTHORITY_EXTENSION_KEY]
                    .clone(),
            )?;
        let projection =
            crate::automations::authority_projection::AutomationAuthorityConsumerProjection::from_validated(
                &extension,
            );
        let launch = SessionLaunch {
            stream_text: false,
            id: "session-envelope-refusal".to_string(),
            project_root: temp_dir.path().display().to_string(),
            cwd: temp_dir.path().display().to_string(),
            harness: "claude".to_string(),
            model: None,
            launch_mode: crate::harness::HarnessLaunchMode::NonInteractive,
            launch_policy: None,
            prompt: "Read the notes.".to_string(),
            title: "envelope refusal".to_string(),
            conversation: None,
            conversation_id: None,
            familiar_id: None,
            caller_familiar_id: None,
        };
        let mut published = false;
        let error = runtime
            .launch_authorized_contained_adopted_session(
                &launch,
                Some(&projection),
                None,
                &mut || {
                    published = true;
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED),
            "{error:#}"
        );
        assert!(!published, "nothing launched");
        Ok(())
    }
}
