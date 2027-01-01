use super::*;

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
fn slow_duplicate_scan_returns_within_its_own_budget_not_the_lifecycle_deadline() -> Result<()> {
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
    let persisted = wait_for_session_status(&conn, &session.id, "failed", Duration::from_secs(10))?;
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
        let result =
            worker_runtime.launch_main_session_observed(&launch, Duration::from_secs(1), || {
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
            });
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
    let outcome = runtime.launch_main_session_observed(&launch, Duration::from_secs(60), || {
        runtime.launch_prepared_session(&launch, None, command, None, false, false)
    })?;
    assert_eq!(outcome, crate::main_session_start::StartupOutcome::Stale);
    assert_eq!(runtime.live_session_accepts_turn(&launch.id)?, None);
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

#[test]
fn daemon_startup_status_socket_uses_unix_socket_for_unix_platform() -> Result<()> {
    let home = Path::new("/tmp/coven-home");
    assert_eq!(
        daemon_startup_status_socket_for_platform(home, DaemonIpcPlatform::Unix)?,
        daemon_socket_path(home).to_string_lossy()
    );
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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
        assert!(other_record.ends_with(&format!("prior_observer_ms=0 interval_us={interval_us}")));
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

#[test]
fn unix_store_initialization_records_typed_sqlite_failures_without_mutating_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("private-unix-home");
    std::fs::create_dir(&home)?;
    let db = home.join(crate::STORE_FILE_NAME);
    let synthetic_bytes = vec![b'A'; 4096];
    std::fs::write(&db, &synthetic_bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600))?;
    }

    let attempt = DaemonStatus {
        pid: 4242,
        started_at: "2026-12-31T00:00:00Z".to_owned(),
        socket: test_daemon_status_socket(&home),
        process_creation_time: None,
    };
    let error = initialize_daemon_store(&home)
        .inspect_err(|err| startup_failure::record_store_failure(&home, &attempt, err))
        .map(drop)
        .expect_err("synthetic unreadable store must fail initialization");
    assert!(
        crate::store::diagnostics::classify_store_error(&error)
            == Some(crate::store::diagnostics::StoreDiagnosticClass::NotADatabase),
        "unexpected store error classification: {error:#}"
    );
    assert_eq!(std::fs::read(&db)?, synthetic_bytes);
    assert!(!daemon_status_path(&home).exists());
    let log = std::fs::read_to_string(daemon_recovery_log_path(&home))?;
    assert!(log.contains("code=store-not-a-database"), "{log}");
    assert!(!log.contains("private-unix-home"), "{log}");

    // Non-regular store path (directory) records store-unreadable.
    let dir_home = tempfile::tempdir()?;
    std::fs::create_dir(dir_home.path().join(crate::STORE_FILE_NAME))?;
    let dir_attempt = DaemonStatus {
        pid: 4243,
        started_at: "2026-12-31T00:00:01Z".to_owned(),
        socket: test_daemon_status_socket(dir_home.path()),
        process_creation_time: None,
    };
    let _ = initialize_daemon_store(dir_home.path())
        .inspect_err(|err| {
            startup_failure::record_store_failure(dir_home.path(), &dir_attempt, err)
        })
        .map(drop)
        .expect_err("directory at store path must fail initialization");
    let dir_log = std::fs::read_to_string(daemon_recovery_log_path(dir_home.path()))?;
    assert!(dir_log.contains("code=store-unreadable"), "{dir_log}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn unix_startup_health_timeout_directs_status_check_and_surfaces_confirmed_store_failure(
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().canonicalize()?;
    let attempt = DaemonStatus {
        pid: 5151,
        started_at: "2026-12-31T00:00:02Z".to_owned(),
        socket: daemon_socket_path(&home).to_string_lossy().into_owned(),
        process_creation_time: None,
    };
    let controller = SystemDaemonStartController::default();

    // Without a confirmed startup_failure record, an expired deadline advises
    // checking daemon status before attempting another start and never falsely
    // reports corruption.
    let expired = LifecycleDeadline::from_instant(Instant::now());
    let timeout_err = controller
        .wait_for_running_daemon(&home, &attempt, expired)
        .expect_err("expired startup health deadline must fail");
    let rendered = format!("{timeout_err:#}");
    assert!(
        rendered.contains("timed out waiting for Coven daemon startup health"),
        "{rendered}"
    );
    assert!(rendered.contains("coven daemon status"), "{rendered}");
    assert!(!rendered.contains("store-corrupt"), "{rendered}");
    assert!(!rendered.contains("store-not-a-database"), "{rendered}");

    // With a confirmed store failure recorded for this exact attempt, the
    // enriched error surfaces the typed store diagnostic while preserving the
    // timeout cause and never extending the deadline.
    let ffi_err = rusqlite::ffi::Error {
        code: rusqlite::ErrorCode::NotADatabase,
        extended_code: 0,
    };
    let store_err = anyhow::Error::new(rusqlite::Error::SqliteFailure(
        ffi_err,
        Some("raw-private-sqlite-text".to_owned()),
    ));
    startup_failure::record_store_failure(&home, &attempt, &store_err);
    let enriched = controller
        .wait_for_running_daemon(
            &home,
            &attempt,
            LifecycleDeadline::after(Duration::from_millis(500))?,
        )
        .expect_err("confirmed store failure must enrich startup timeout");
    let enriched_text = format!("{enriched:#}");
    assert!(
        enriched_text.contains("store-not-a-database"),
        "{enriched_text}"
    );
    assert!(
        enriched_text.contains("preserve coven.sqlite3"),
        "{enriched_text}"
    );
    assert!(
        !enriched_text.contains("raw-private-sqlite-text"),
        "{enriched_text}"
    );
    Ok(())
}
