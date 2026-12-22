use super::*;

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
pub(super) fn ensure_loopback_addrs(addrs: &[SocketAddr]) -> Result<()> {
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
pub(super) fn is_client_disconnect(error: &anyhow::Error) -> bool {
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
pub(super) fn serve_accepted_tcp_connection(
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
pub(super) fn serve_accepted_tcp_connection_with_keep_alive(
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
pub(super) fn bind_api_socket_with_publisher(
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

pub(super) const DAEMON_RECOVERY_LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const DAEMON_RECOVERY_LOG_BACKUPS: u8 = 3;
pub(super) const DAEMON_RECOVERY_LOG_TRUNCATION_MARKER: &str = "... [truncated]\n";

pub(super) fn recovery_log_lock() -> &'static Mutex<()> {
    static LOCK: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

pub(super) fn format_daemon_recovery_log_entry(timestamp: &str, msg: &str) -> String {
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

pub(super) fn rotate_recovery_log(path: &Path, incoming_bytes: u64, max_bytes: u64, backups: u8) {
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

pub(super) fn start_threads_proposal_scheduler(coven_home: &Path) -> Result<()> {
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
pub(super) const LIVENESS_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// How long a registered session may lack a live harness before a `running`
/// row is orphaned (#1196). A normal exit persists within milliseconds of
/// leaving the registry. The margin absorbs an event-writer backlog, so the
/// sweep only settles exits that were never going to land.
pub(super) const LOST_SESSION_GRACE: Duration = Duration::from_secs(120);

/// Reconcile sessions whose harness died without a persisted exit. Before
/// this, only a daemon restart moved them out of `running` (#1196).
pub(super) fn start_session_liveness_sweeper(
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
pub(super) fn process_group_live(group: u32) -> bool {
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

pub(super) fn start_store_maintenance_scheduler(coven_home: &Path) -> Result<()> {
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

pub(super) fn refresh_storage_health_after_maintenance(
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

pub(super) fn record_store_maintenance_failure(coven_home: &Path, details: &str) {
    record_store_maintenance_failure_with_free_disk_check(
        coven_home,
        details,
        fs2::available_space(coven_home),
    );
}

pub(super) fn record_store_maintenance_failure_with_free_disk_check(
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
