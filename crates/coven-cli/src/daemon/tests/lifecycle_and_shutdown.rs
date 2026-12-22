use super::*;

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
fn termination_signal_requests_graceful_cleanup_instead_of_immediate_exit() {
    let _test_lock = DAEMON_TERMINATION_TEST_LOCK
        .lock()
        .expect("termination test lock");
    DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
    handle_termination_signal(libc::SIGTERM);
    assert!(daemon_termination_requested());
    DAEMON_TERMINATION_REQUESTED.store(false, Ordering::Release);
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
fn http_response_reader_stops_at_content_length_without_eof() -> Result<()> {
    let response = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: keep-alive\r\n\r\n{\"ok\":true}";
    let mut reader = std::io::Cursor::new(response);

    let (status, body) =
        read_http_response_with_deadline(&mut reader, Duration::from_millis(100), 1024)?;

    assert_eq!(status, 200);
    assert_eq!(body, br#"{"ok":true}"#);
    Ok(())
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
            keep_alive: None,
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
            keep_alive: None,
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

#[test]
fn daemon_harness_receives_maintenance_participant_without_debug_disclosure() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let gate = crate::maintenance_gate::MaintenanceGate::at_for_test(temp_dir.path().to_path_buf());
    let writer = gate.acquire_writer("daemon-session", "session")?;
    let expected_capability = writer.participant_capability()?;
    let mut command =
        pty_runner::HarnessCommand::fixture("echo", Vec::new(), temp_dir.path().to_path_buf());

    LiveSessionRuntime::apply_writer_participant(&mut command, Some(&writer))?;

    assert_eq!(
        command.environment_override_for_test(crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV),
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
        command.environment_override_for_test(crate::maintenance_gate::MAINTENANCE_PARTICIPANT_ENV),
        None
    );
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
fn shutdown_budget_closes_gate_while_spawn_closure_is_stalled_before_publication() -> Result<()> {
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
        serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[]).expect("serve tcp");
    });

    let mut client = TcpStream::connect(addr).expect("connect");
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("read timeout");
    client
        .write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n")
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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
fn unix_verified_stop_never_signals_a_substituted_numeric_pid() -> Result<()> {
    // No latency is asserted: the peer is refused after one local round
    // trip, so this deadline is only a hang guard for that exchange.
    let (error, still_running) =
        stop_against_substituted_numeric_pid(LifecycleDeadline::after(Duration::from_secs(60))?)?;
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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

#[cfg(unix)]
#[test]
fn daemon_status_from_default_socket_returns_none_when_socket_is_absent() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;

    assert_eq!(daemon_status_from_default_socket(temp_dir.path())?, None);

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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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

    let error = background_server_status_with_controller(temp_dir.path(), &AmbiguousPidController)
        .expect_err("ambiguous PID liveness must fail closed");
    assert!(error
        .to_string()
        .contains("could not determine whether Coven daemon pid 12345 is alive"));
    assert_eq!(read_status(temp_dir.path())?, Some(status));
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
