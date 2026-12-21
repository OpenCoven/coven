use super::*;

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

    let request = read_bounded_test_request(&mut reader, Instant::now() + Duration::from_secs(1));
    writer.join().expect("delayed request writer")?;

    assert_eq!(request?, "GET /health HTTP/1.1\r\n\r\n");
    Ok(())
}

#[test]
fn supervised_status_acl_accepts_only_access_allowed_aces() {
    assert!(is_windows_access_allowed_ace_type(0));
    assert!(!is_windows_access_allowed_ace_type(1));
    assert!(!is_windows_access_allowed_ace_type(9));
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
    let command =
        pty_runner::windows_detached_stub_command(temp_dir.path(), "queries", Some(&trace_file))?;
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
    let (observer, registration) = runtime.observer_for_session("completed-session".to_string());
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

#[cfg(any(unix, windows))]
#[test]
fn adopted_stream_registration_publishes_running_before_blocked_prompt_and_is_killable(
) -> Result<()> {
    assert_adopted_publication_precedes_blocked_delivery(true)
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
            anyhow::anyhow!("original delivery failure").context(InitialStreamPromptDeliveryFailed),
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
            let error = result.expect_err("exit without stale evidence must retain delivery error");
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

#[test]
fn main_session_idle_requires_results_for_all_submitted_stream_turns() -> Result<()> {
    let runtime = LiveSessionRuntime::default();
    let (_output, registration) = runtime.observer_for_session_with_writer("stream".into(), None);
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
fn kill_event_commits_before_concurrent_exit() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
    crate::store::insert_session(&conn, &session_record("kill-exit-session"))?;
    drop(conn);

    let runtime = LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf());
    let (observer, registration) = runtime.observer_for_session("kill-exit-session".to_string());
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
                    keep_alive: None,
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

        fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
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
        .launch_authorized_contained_adopted_session(&launch, Some(&projection), None, &mut || {
            published = true;
            Ok(())
        })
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
