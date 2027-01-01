#[cfg(windows)]
use super::*;

#[cfg(any(windows, test))]
pub(super) fn owner_only_pipe_sddl(owner_sid: &str) -> String {
    format!("O:{owner_sid}D:(A;;GA;;;OW)")
}

#[cfg(windows)]
pub(super) fn owner_only_pipe_security_descriptor(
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
pub(super) fn install_daemon_lifetime_job() -> Result<()> {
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
pub(super) fn install_daemon_lifetime_job_with(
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
pub(super) fn serve_forever_with_lifetime_job_installer(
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
pub(super) fn retain_windows_shutdown_connection(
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

#[cfg(windows)]
pub(super) fn serve_named_pipe_connection(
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
