use super::*;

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
                source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "access denied"),
            }))
        },
    );

    assert!(result.is_err());
    assert_eq!(calls.get(), 1);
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
    let descendant_result = await_daemon_shutdown_descendant_exit(descendant_pid, "runtime drop");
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
            activation_runtime.register("blocked-prompt".to_string(), input, Box::new(process_tree))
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
#[test]
fn adopted_piped_registration_publishes_running_before_blocked_prompt_and_is_killable() -> Result<()>
{
    assert_adopted_publication_precedes_blocked_delivery(false)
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
            let outcome =
                runtime.launch_main_session_observed(&launch, Duration::from_secs(60), || {
                    runtime.launch_prepared_session(&launch, None, command, None, false, false)
                })?;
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

#[test]
fn windows_status_creation_time_matches_the_same_live_process() -> Result<()> {
    let creation_time = 134_157_822_123_456_789_u64;
    let status = parse_daemon_status(&windows_status_fixture(Some(&creation_time.to_string())))?;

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

#[cfg(windows)]
#[test]
fn windows_background_daemon_spawn_is_detached() {
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

    let flags = windows_daemon_creation_flags();

    assert_ne!(flags & DETACHED_PROCESS, 0);
    assert_ne!(flags & CREATE_NEW_PROCESS_GROUP, 0);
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
fn windows_discovery_retries_a_busy_pipe_until_an_owner_only_instance_is_available() -> Result<()> {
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

#[test]
fn legacy_pipe_fixture_serves_health_with_or_without_an_observed_empty_connection() -> Result<()> {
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
fn legacy_pipe_fixture_does_not_treat_read_errors_or_malformed_requests_as_empty() -> Result<()> {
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

#[test]
fn windows_startup_wait_timeout_directs_status_check_and_surfaces_confirmed_store_failure(
) -> Result<()> {
    let temp = tempfile::tempdir()?;
    let status = parse_daemon_status(&windows_status_fixture(None))?;

    // Without a confirmed store failure record, Windows startup wait preserves
    // `last_readiness=...`, directs checking daemon status, and never reports
    // false corruption.
    let expired = LifecycleDeadline::from_instant(Instant::now());
    let observer = startup_failure::Observer::start(temp.path(), &status, expired);
    let wait_result =
        wait_for_windows_running_daemon_with_identity_probe_until(&status, expired, |_, _| {
            Ok(None)
        });
    let timeout_error = observer
        .enrich(wait_result, expired)
        .expect_err("expired Windows startup deadline must fail");
    let timeout_rendered = format!("{timeout_error:#}");
    assert!(
        timeout_rendered.contains("timed out waiting for Coven daemon startup health"),
        "{timeout_rendered}"
    );
    assert!(
        timeout_rendered.contains("last_readiness=not-probed"),
        "{timeout_rendered}"
    );
    assert!(
        timeout_rendered.contains("coven daemon status"),
        "{timeout_rendered}"
    );
    assert!(
        !timeout_rendered.contains("store-corrupt")
            && !timeout_rendered.contains("store-not-a-database"),
        "{timeout_rendered}"
    );

    // With a confirmed SQLite store failure recorded for the Windows attempt,
    // enrichment surfaces the exact typed store diagnostic while preserving the
    // Windows readiness timeout cause and never leaking raw SQLite strings.
    let ffi_err = rusqlite::ffi::Error {
        code: rusqlite::ErrorCode::NotADatabase,
        extended_code: 0,
    };
    let store_err = anyhow::Error::new(rusqlite::Error::SqliteFailure(
        ffi_err,
        Some("windows-private-sqlite-detail".to_owned()),
    ));
    startup_failure::record_store_failure(temp.path(), &status, &store_err);
    let deadline = LifecycleDeadline::after(Duration::from_millis(500))?;
    let observer = startup_failure::Observer::start(temp.path(), &status, deadline);
    let wait_result =
        wait_for_windows_running_daemon_with_identity_probe_until(&status, deadline, |_, _| {
            Ok(None)
        });
    let enriched = observer
        .enrich(wait_result, deadline)
        .expect_err("confirmed Windows store failure must enrich timeout");
    let rendered = format!("{enriched:#}");
    assert!(rendered.contains("store-not-a-database"), "{rendered}");
    assert!(rendered.contains("preserve coven.sqlite3"), "{rendered}");
    assert!(
        rendered.contains("last_readiness=unavailable-or-unmatched-health"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("windows-private-sqlite-detail"),
        "{rendered}"
    );
    Ok(())
}
