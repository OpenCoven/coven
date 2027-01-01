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
    recover_orphaned_sessions(coven_home, &started_at).inspect_err(|error| {
        startup_store.close_before_reporting_failure();
        startup_failure::record_store_failure(coven_home, &status, error);
    })?;
    startup.append(coven_home, StartupCheckpoint::OrphanedSessionsEnd);
    recover_stale_created_sessions(coven_home, &started_at).inspect_err(|error| {
        startup_store.close_before_reporting_failure();
        startup_failure::record_store_failure(coven_home, &status, error);
    })?;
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
        let store_pool = runtime.store_pool();
        let rev_before = etag_key
            .as_ref()
            .and_then(|_| etag_cache::capture_store_revision(coven_home, store_pool));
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
            if etag_cache::capture_store_revision(coven_home, store_pool).as_ref() == Some(&before)
            {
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
mod tests;
