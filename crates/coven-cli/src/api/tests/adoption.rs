use super::*;

#[test]
fn cancellation_replay_is_pending_while_the_first_runtime_stop_is_in_flight() -> anyhow::Result<()>
{
    struct BlockingKillRuntime {
        calls: std::sync::atomic::AtomicUsize,
        started: std::sync::mpsc::SyncSender<()>,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl SessionRuntime for BlockingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                self.started.send(())?;
                self.release
                    .lock()
                    .map_err(|_| anyhow::anyhow!("release channel mutex poisoned"))?
                    .recv()?;
                Ok(())
            } else {
                anyhow::bail!("duplicate runtime stop")
            }
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:concurrent",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = std::sync::Arc::new(BlockingKillRuntime {
        calls: std::sync::atomic::AtomicUsize::new(0),
        started: started_tx,
        release: std::sync::Mutex::new(release_rx),
    });
    let first_home = temp_dir.path().to_path_buf();
    let first_body = body.clone();
    let first_runtime = std::sync::Arc::clone(&runtime);
    let first = std::thread::spawn(move || {
        post_cancellation(&first_home, &first_body, first_runtime.as_ref())
    });
    started_rx.recv_timeout(std::time::Duration::from_secs(5))?;

    let pending = post_cancellation(temp_dir.path(), &body, runtime.as_ref())?;
    assert_eq!(pending.status, 409, "{}", pending.body);
    let pending: Value = serde_json::from_str(&pending.body)?;
    assert_eq!(pending["error"]["code"], "CANCEL_PENDING");
    assert_eq!(
        runtime.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a concurrent replay must not issue a second runtime stop"
    );
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let timeout_failures = crate::automations::runner::enforce_run_timeouts(
        &conn,
        runtime.as_ref(),
        UtcTime::now() + jiff::SignedDuration::from_mins(31),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(
        timeout_failures.is_empty(),
        "timeout enforcement must defer to the cancellation stop owner"
    );
    assert_eq!(
        runtime.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "timeout enforcement must not issue a second runtime stop"
    );
    let definition = crate::automations::store::get_definition(&conn, "cancellation-target")?
        .context("fixture definition must exist")?;
    let definition: Value = serde_json::from_str(&definition.definition_json)?;
    drop(conn);
    let conflicting_command = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:cancel:cancellation-target:concurrent",
        "expectedRevision": 1,
        "definition": definition
    })
    .to_string();
    let conflict = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&conflicting_command),
    )?;
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert!(
        conflict
            .body
            .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#),
        "{}",
        conflict.body
    );

    release_tx.send(())?;
    let completed = first
        .join()
        .map_err(|_| anyhow::anyhow!("first cancellation request panicked"))??;
    assert_eq!(completed.status, 200, "{}", completed.body);
    let replayed = post_cancellation(temp_dir.path(), &body, runtime.as_ref())?;
    assert_eq!(replayed.status, 200, "{}", replayed.body);
    assert_eq!(runtime.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn cancellation_after_the_run_deadline_settles_as_timeout() -> anyhow::Result<()> {
    struct CountingKillRuntime(std::sync::atomic::AtomicUsize);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        rusqlite::params![
            run_id,
            (UtcTime::now() - jiff::SignedDuration::from_secs(1)).rfc3339_offset()
        ],
    )?;
    drop(conn);

    let runtime = CountingKillRuntime(std::sync::atomic::AtomicUsize::new(0));
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:past-deadline",
        &run_id,
        &attempt_id,
        &session_id,
        "too late to cancel",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(rejected.status, 422, "{}", rejected.body);
    assert!(
        rejected.body.contains(r#""code":"ILLEGAL_TRANSITION""#),
        "{}",
        rejected.body
    );
    assert_eq!(
        runtime.0.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the overdue request must route through the timeout stop"
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let lifecycle: (String, String, String, Option<String>) = conn.query_row(
        "SELECT r.status, o.state, a.state, a.failure_class
                 FROM automation_runs AS r
                 JOIN automation_occurrences AS o ON o.id = r.occurrence_id
                 JOIN automation_attempts AS a ON a.run_id = r.id
                 WHERE r.id = ?1",
        [&run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(
        lifecycle,
        (
            "failed".to_string(),
            "failed".to_string(),
            "timed_out".to_string(),
            Some("timeout".to_string()),
        )
    );
    Ok(())
}

#[test]
fn crash_after_stop_fence_never_reissues_cancellation_kill() -> anyhow::Result<()> {
    struct CountingKillRuntime(std::sync::atomic::AtomicUsize);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:fence-crash",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    crate::automations::cancellation::set_after_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash after durable stop fence")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(crashed.is_err(), "the fixture must simulate a crash");

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
                 SET execution_expires_at = ?2
                 WHERE adoption_key = ?1 AND state = 'stopping'",
        rusqlite::params!["adopt:cancel:cancellation-target:fence-crash", expired],
    )?;
    conn.execute(
        "UPDATE automation_stop_fences
                 SET execution_expires_at = ?2
                 WHERE operation_key = ?1",
        rusqlite::params!["adopt:cancel:cancellation-target:fence-crash", expired],
    )?;
    drop(conn);

    let runtime = CountingKillRuntime(std::sync::atomic::AtomicUsize::new(0));
    let recovered = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(recovered.status, 200, "{}", recovered.body);
    let recovered: Value = serde_json::from_str(&recovered.body)?;
    assert_eq!(recovered["event"]["payload"]["status"], "recovery_required");
    assert_eq!(
        runtime.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an expired stop fence is an unknown external outcome"
    );
    Ok(())
}

#[test]
fn completion_between_reconciliation_and_stop_fence_wins() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let hook_home = temp_dir.path().to_path_buf();
    let hook_session = session_id.clone();
    crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(move || {
        let conn = store::open_store(&store_path(&hook_home)).unwrap();
        let completed_at = current_timestamp();
        assert!(store::update_session_terminal_if_active(
            &conn,
            &hook_session,
            "completed",
            Some(0),
            &completed_at,
        )
        .unwrap());
        assert_eq!(
            crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
                .unwrap()
                .succeeded,
            1
        );
    })));

    let body = cancellation_body(
        "adopt:cancel:cancellation-target:completion-before-fence",
        &run_id,
        &attempt_id,
        &session_id,
        "too late to cancel",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(rejected.status, 422, "{}", rejected.body);
    let rejected: Value = serde_json::from_str(&rejected.body)?;
    assert_eq!(rejected["error"]["code"], "ILLEGAL_TRANSITION");
    assert_eq!(
        rejected["error"]["message"],
        "automation completion already won the cancellation race"
    );
    let history = cancellation_history(temp_dir.path())?;
    assert_eq!(
        history["event"]["payload"]["runs"][0]["status"],
        "succeeded"
    );
    Ok(())
}

#[test]
fn runtime_authority_terminal_race_after_stop_fence_recovers_across_replays_and_restarts(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute_batch("DROP TRIGGER automation_run_authority_profile_immutable;")?;
    conn.execute(
        "UPDATE automation_runs
         SET authority_profile = ?2
         WHERE id = ?1",
        rusqlite::params![
            run_id,
            crate::automations::contract::authority::AUTHORITY_PROFILE
        ],
    )?;
    drop(conn);

    let body = cancellation_body(
        "adopt:cancel:cancellation-target:authority-recovery",
        &run_id,
        &attempt_id,
        &session_id,
        "recover an authority-bound terminal session",
    );
    let runtime = TerminalDuringKillRuntime {
        coven_home: temp_dir.path().to_path_buf(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    for pass in 0..3 {
        let recovered = post_cancellation(temp_dir.path(), &body, &runtime)?;
        assert_eq!(recovered.status, 200, "pass {pass}: {}", recovered.body);
        let recovered: Value = serde_json::from_str(&recovered.body)?;
        assert_eq!(
            recovered["event"]["payload"]["status"], "recovery_required",
            "pass {pass}"
        );

        let conn = store::open_store(&store_path(temp_dir.path()))?;
        assert_eq!(
            crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
                .map_err(anyhow::Error::msg)?,
            crate::automations::runner::SettlementReport::default(),
            "pass {pass}"
        );
        let lifecycle: (
            String,
            Option<String>,
            String,
            String,
            String,
            String,
            i64,
            String,
        ) = conn.query_row(
            "SELECT o.state, o.failure_reason, r.status, a.state, s.status, c.state,
                    (SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = r.id),
                    (
                        SELECT outcome
                        FROM automation_command_adoptions
                        WHERE adoption_key = c.adoption_key
                    )
             FROM automation_runs AS r
             JOIN automation_occurrences AS o ON o.id = r.occurrence_id
             JOIN automation_attempts AS a ON a.run_id = r.id
             JOIN sessions AS s ON s.id = a.session_id
             JOIN automation_cancellations AS c ON c.run_id = r.id
             WHERE r.id = ?1 AND a.id = ?2",
            rusqlite::params![run_id, attempt_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            },
        )?;
        assert_eq!(
            lifecycle,
            (
                "recovery_required".to_string(),
                Some(
                    "trusted runtime terminal evidence is required before Runtime Authority settlement"
                        .to_string()
                ),
                "running".to_string(),
                "started".to_string(),
                "completed".to_string(),
                "recovery_required".to_string(),
                0,
                "committed".to_string(),
            ),
            "pass {pass}"
        );
        drop(conn);
    }
    assert_eq!(
        runtime.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "replay and restart must not reissue the runtime stop"
    );
    Ok(())
}

#[test]
fn base_terminal_race_after_stop_fence_remains_completion_won_across_replay() -> anyhow::Result<()>
{
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:base-terminal-race",
        &run_id,
        &attempt_id,
        &session_id,
        "completion must remain authoritative",
    );
    let runtime = TerminalDuringKillRuntime {
        coven_home: temp_dir.path().to_path_buf(),
        calls: std::sync::atomic::AtomicUsize::new(0),
    };
    for pass in 0..3 {
        let rejected = post_cancellation(temp_dir.path(), &body, &runtime)?;
        assert_eq!(rejected.status, 422, "pass {pass}: {}", rejected.body);
        let rejected: Value = serde_json::from_str(&rejected.body)?;
        assert_eq!(
            rejected["error"]["code"], "ILLEGAL_TRANSITION",
            "pass {pass}"
        );
        assert_eq!(
            rejected["error"]["message"], "automation completion already won the cancellation race",
            "pass {pass}"
        );
    }
    assert_eq!(
        runtime.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "replay must preserve the completion-won cancellation rejection"
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert_eq!(
        crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
            .map_err(anyhow::Error::msg)?
            .succeeded,
        1
    );
    let lifecycle: (String, String, String, String, String, i64, String) = conn.query_row(
        "SELECT o.state, r.status, a.state, s.status, c.state,
                (SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = r.id),
                (
                    SELECT outcome
                    FROM automation_command_adoptions
                    WHERE adoption_key = c.adoption_key
                )
         FROM automation_runs AS r
         JOIN automation_occurrences AS o ON o.id = r.occurrence_id
         JOIN automation_attempts AS a ON a.run_id = r.id
         JOIN sessions AS s ON s.id = a.session_id
         JOIN automation_cancellations AS c ON c.run_id = r.id
         WHERE r.id = ?1 AND a.id = ?2",
        rusqlite::params![run_id, attempt_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    assert_eq!(
        lifecycle,
        (
            "succeeded".to_string(),
            "succeeded".to_string(),
            "succeeded".to_string(),
            "completed".to_string(),
            "rejected".to_string(),
            0,
            "rejected".to_string(),
        )
    );
    Ok(())
}

#[test]
fn runtime_authority_cancellation_recovery_resumes_after_recovery_state_crash_window(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute_batch("DROP TRIGGER automation_run_authority_profile_immutable;")?;
    conn.execute(
        "UPDATE automation_runs
         SET authority_profile = ?2
         WHERE id = ?1",
        rusqlite::params![
            run_id,
            crate::automations::contract::authority::AUTHORITY_PROFILE
        ],
    )?;
    drop(conn);

    let body = cancellation_body(
        "adopt:cancel:cancellation-target:authority-recovery-crash",
        &run_id,
        &attempt_id,
        &session_id,
        "recover after authority state was held",
    );
    crate::automations::cancellation::set_after_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash after durable stop ownership")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(crashed.is_err(), "the fixture must simulate a crash");

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert!(store::update_session_terminal_if_active(
        &conn,
        &session_id,
        "completed",
        Some(0),
        &current_timestamp(),
    )?);
    crate::automations::runner::mark_terminal_stop_for_recovery(
        &conn,
        &run_id,
        &session_id,
        "cancellation stop outcome was not durably recorded",
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'stopping'",
        rusqlite::params![
            "adopt:cancel:cancellation-target:authority-recovery-crash",
            expired
        ],
    )?;
    conn.execute(
        "UPDATE automation_stop_fences
         SET execution_expires_at = ?2
         WHERE operation_key = ?1",
        rusqlite::params![
            "adopt:cancel:cancellation-target:authority-recovery-crash",
            expired
        ],
    )?;
    drop(conn);

    for pass in 0..3 {
        let conn = store::open_store(&store_path(temp_dir.path()))?;
        let reconciled = crate::automations::cancellation::reconcile_expired_cancellations(
            &conn,
            &NoopSessionRuntime,
            UtcTime::now(),
        )
        .map_err(anyhow::Error::msg)?;
        assert_eq!(reconciled, i64::from(pass == 0) as usize, "pass {pass}");
        drop(conn);

        let recovered = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
        assert_eq!(recovered.status, 200, "pass {pass}: {}", recovered.body);
        let recovered: Value = serde_json::from_str(&recovered.body)?;
        assert_eq!(
            recovered["event"]["payload"]["status"], "recovery_required",
            "pass {pass}"
        );
    }
    Ok(())
}

#[test]
fn base_cancellation_recovery_preserves_known_terminal_completion() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:base-terminal-recovery",
        &run_id,
        &attempt_id,
        &session_id,
        "do not hide known completion",
    );
    crate::automations::cancellation::set_after_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash after durable stop ownership")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(crashed.is_err(), "the fixture must simulate a crash");

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    crate::automations::runner::mark_active_attempts_for_restart_reconciliation(
        &conn,
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(store::update_session_terminal_if_active(
        &conn,
        &session_id,
        "completed",
        Some(0),
        &current_timestamp(),
    )?);
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'stopping'",
        rusqlite::params![
            "adopt:cancel:cancellation-target:base-terminal-recovery",
            expired
        ],
    )?;
    conn.execute(
        "UPDATE automation_stop_fences
         SET execution_expires_at = ?2
         WHERE operation_key = ?1",
        rusqlite::params![
            "adopt:cancel:cancellation-target:base-terminal-recovery",
            expired
        ],
    )?;

    assert_eq!(
        crate::automations::cancellation::reconcile_expired_cancellations(
            &conn,
            &NoopSessionRuntime,
            UtcTime::now(),
        )
        .map_err(anyhow::Error::msg)?,
        1
    );
    drop(conn);

    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(rejected.status, 422, "{}", rejected.body);
    let rejected: Value = serde_json::from_str(&rejected.body)?;
    assert_eq!(rejected["error"]["code"], "ILLEGAL_TRANSITION");
    let history = cancellation_history(temp_dir.path())?;
    assert_eq!(
        history["event"]["payload"]["runs"][0]["status"],
        "succeeded"
    );
    assert_eq!(
        history["event"]["payload"]["runs"][0]["attempts"][0]["state"],
        "succeeded"
    );
    Ok(())
}

#[test]
fn base_cancellation_recovery_preserves_unknown_failed_stop() -> anyhow::Result<()> {
    assert_failed_stop_restart_recovery(false)
}

#[test]
fn base_cancellation_recovery_resumes_after_ambiguity_was_committed() -> anyhow::Result<()> {
    assert_failed_stop_restart_recovery(true)
}

#[test]
fn reconciled_cancellation_of_a_held_run_claims_no_completion() -> anyhow::Result<()> {
    assert_reconciled_cancellation_of_a_failed_run(true)
}

#[test]
fn reconciled_cancellation_of_a_finished_failed_run_claims_no_completion() -> anyhow::Result<()> {
    assert_reconciled_cancellation_of_a_failed_run(false)
}

#[test]
fn owner_recovery_waits_for_a_pending_cancellation_on_a_killed_session() -> anyhow::Result<()> {
    assert_owner_recovery_waits_for_a_pending_cancellation("killed")
}

#[test]
fn owner_recovery_waits_for_a_pending_cancellation_on_an_orphaned_session() -> anyhow::Result<()> {
    assert_owner_recovery_waits_for_a_pending_cancellation("orphaned")
}

#[test]
fn a_cancellation_pending_across_an_owner_retry_marks_only_its_own_attempt() -> anyhow::Result<()> {
    use crate::automations::recovery::RecoveryExecution;

    let adoption_key = "adopt:cancel:cancellation-target:pending-across-retry";
    let (temp_dir, run_id, attempt_id, occurrence_id) =
        crash_cancellation_after_its_ambiguity(adoption_key, "orphaned")?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    // A store from before recovery waited for the cancellation: the
    // owner's retry ran under it and dispatched attempt 2.
    let set_cancellation = |state: &str| {
        conn.execute(
            "UPDATE automation_cancellations SET state = ?2 WHERE adoption_key = ?1",
            rusqlite::params![adoption_key, state],
        )
    };
    set_cancellation("rejected")?;
    let RecoveryExecution::Success { .. } =
        retry_recovery(&conn, &occurrence_id, "adopt:recover:under-pending")?
    else {
        panic!("the retry was refused");
    };
    set_cancellation("stopping")?;
    dispatch_retry(&conn, &run_id)?;
    assert_eq!(
        recovery_state(&conn, &run_id)?,
        recovery_state_of("running", "running", "stopping", &["ambiguous", "started"])
    );

    // The cancellation's unconfirmed stop cannot reach attempt 2.
    assert!(
        crate::automations::runner::mark_unconfirmed_attempt_stop_for_recovery(
            &conn,
            &run_id,
            &attempt_id,
            "cancellation stop outcome was not durably recorded",
            UtcTime::now(),
        )
        .is_err()
    );
    assert_eq!(
        recovery_state(&conn, &run_id)?,
        recovery_state_of("running", "running", "stopping", &["ambiguous", "started"])
    );

    // Its reconciliation answers from its own ambiguous attempt.
    assert_eq!(pass_after_cancellation_lease(&conn, adoption_key)?, 1);
    assert_eq!(
        recovery_state(&conn, &run_id)?,
        recovery_state_of(
            "running",
            "running",
            "recovery_required",
            &["ambiguous", "started"]
        )
    );
    Ok(())
}

#[test]
fn command_adoption_keys_cannot_alias_attempt_keys() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let attempt_key: String = conn.query_row(
        "SELECT adoption_key FROM automation_attempts WHERE id = ?1",
        [&attempt_id],
        |row| row.get(0),
    )?;
    drop(conn);

    let cancel_body = cancellation_body(
        &attempt_key,
        &run_id,
        &attempt_id,
        &session_id,
        "must not alias attempt adoption",
    );
    let cancellation = post_cancellation(temp_dir.path(), &cancel_body, &NoopSessionRuntime)?;
    assert_eq!(cancellation.status, 409, "{}", cancellation.body);
    assert!(
        cancellation
            .body
            .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#),
        "{}",
        cancellation.body
    );

    let disable = json!({
        "action": "coven.automations.definition.disable.v1",
        "adoptionKey": attempt_key,
        "expectedRevision": 1,
        "id": "cancellation-target",
        "reason": "must not alias attempt adoption"
    })
    .to_string();
    let definition = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&disable),
    )?;
    assert_eq!(definition.status, 409, "{}", definition.body);
    assert!(
        definition
            .body
            .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#),
        "{}",
        definition.body
    );
    Ok(())
}

#[test]
fn attempt_adoption_keys_cannot_alias_command_keys() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, _session_id) = start_running_automation_for_cancellation()?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let occurrence_id: String = conn.query_row(
        "SELECT occurrence_id FROM automation_attempts WHERE id = ?1",
        [&attempt_id],
        |row| row.get(0),
    )?;
    let command_key = "adopt:cancel:cancellation-target:command-owned";
    let now = current_timestamp();
    conn.execute(
        "INSERT INTO automation_command_reservations (
             adoption_key, request_digest, command, reserved_at
         ) VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![command_key, "digest", "cancel", now],
    )?;

    let error = conn
        .execute(
            "INSERT INTO automation_attempts (
                 id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, dispatch_generation, state,
                 prior_attempt_number, prior_disposition, retry_classification,
                 not_before, opened_at
             ) VALUES (?1, ?2, ?3, 2, ?4, 1, 0, 'adopted',
                       1, 'failed', 'operator_retry', ?5, ?5)",
            rusqlite::params![
                "attempt-command-key-alias",
                run_id,
                occurrence_id,
                command_key,
                now
            ],
        )
        .expect_err("attempt insert must reject a command-owned adoption key");
    assert!(
        error
            .to_string()
            .contains("automation adoption key is already used by a command"),
        "{error}"
    );
    Ok(())
}

#[test]
fn cancellation_defers_to_an_in_flight_timeout_stop() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
    let runtime = std::sync::Arc::new(BlockingTimeoutRuntime {
        calls: std::sync::atomic::AtomicUsize::new(0),
        started: started_tx,
        release: std::sync::Mutex::new(release_rx),
    });
    let timeout_home = temp_dir.path().to_path_buf();
    let timeout_runtime = std::sync::Arc::clone(&runtime);
    let timeout = std::thread::spawn(move || -> anyhow::Result<Vec<String>> {
        let conn = store::open_store(&store_path(&timeout_home))?;
        crate::automations::runner::enforce_run_timeouts(
            &conn,
            timeout_runtime.as_ref(),
            UtcTime::now() + jiff::SignedDuration::from_mins(31),
        )
        .map_err(anyhow::Error::msg)
    });
    started_rx.recv_timeout(std::time::Duration::from_secs(5))?;

    let body = cancellation_body(
        "adopt:cancel:cancellation-target:timeout-owned",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, runtime.as_ref())?;
    assert_eq!(rejected.status, 409, "{}", rejected.body);
    assert!(
        rejected.body.contains(r#""code":"CANCEL_PENDING""#),
        "{}",
        rejected.body
    );
    assert_eq!(
        runtime.calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "cancellation must not issue a second runtime stop"
    );

    release_tx.send(())?;
    let failures = timeout
        .join()
        .map_err(|_| anyhow::anyhow!("timeout enforcement panicked"))??;
    assert!(failures.is_empty(), "{failures:?}");
    assert_eq!(runtime.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn invalid_cancellation_consumes_a_valid_adoption_key() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let mut invalid: Value = serde_json::from_str(&cancellation_body(
        "adopt:cancel:cancellation-target:invalid",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    ))?;
    invalid["scope"] = json!("attempt");
    let invalid_body = serde_json::to_string(&invalid)?;
    let rejected = post_cancellation(temp_dir.path(), &invalid_body, &NoopSessionRuntime)?;
    assert_eq!(rejected.status, 400, "{}", rejected.body);

    invalid["scope"] = json!("run");
    let corrected_body = serde_json::to_string(&invalid)?;
    let replay_mismatch = post_cancellation(temp_dir.path(), &corrected_body, &NoopSessionRuntime)?;
    assert_eq!(replay_mismatch.status, 409, "{}", replay_mismatch.body);
    let replay_mismatch: Value = serde_json::from_str(&replay_mismatch.body)?;
    assert_eq!(replay_mismatch["error"]["code"], "ADOPTION_REPLAY_MISMATCH");
    Ok(())
}

#[test]
fn expired_stopping_cancellation_never_reissues_the_runtime_stop() -> anyhow::Result<()> {
    struct PanicKillRuntime {
        home: std::path::PathBuf,
        session_id: String,
    }

    impl SessionRuntime for PanicKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            let conn = store::open_store(&store_path(&self.home))?;
            assert!(store::update_session_terminal_if_active(
                &conn,
                &self.session_id,
                "failed",
                Some(1),
                &current_timestamp(),
            )?);
            panic!("synthetic crash after the durable stopping transition")
        }
    }

    struct CountingKillRuntime(std::sync::atomic::AtomicUsize);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:crash-window",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let crashing_runtime = PanicKillRuntime {
        home: temp_dir.path().to_path_buf(),
        session_id: session_id.clone(),
    };
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &crashing_runtime)
    }));
    assert!(
        crashed.is_err(),
        "the fixture must simulate a process crash"
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'stopping'",
        rusqlite::params![
            "adopt:cancel:cancellation-target:crash-window",
            (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset()
        ],
    )?;

    let runtime = CountingKillRuntime(std::sync::atomic::AtomicUsize::new(0));
    let reconciled = crate::automations::cancellation::reconcile_expired_cancellations(
        &conn,
        &runtime,
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(
        reconciled, 1,
        "daemon reconciliation must consume the expired cancellation without client replay"
    );
    drop(conn);
    let recovered = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(recovered.status, 200, "{}", recovered.body);
    let recovered: Value = serde_json::from_str(&recovered.body)?;
    assert_eq!(recovered["event"]["payload"]["status"], "recovery_required");
    assert_eq!(
        runtime.0.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an expired stopping lease represents an unknown outcome and must never repeat kill"
    );
    Ok(())
}

#[test]
fn expired_requested_cancellation_defers_to_timeout_authority() -> anyhow::Result<()> {
    struct CountingKillRuntime(std::sync::atomic::AtomicUsize);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:requested-timeout",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash before durable stop ownership")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(
        crashed.is_err(),
        "the fixture must leave a requested cancellation for recovery"
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let reconciled_at = UtcTime::now();
    let expired = (reconciled_at - jiff::SignedDuration::from_secs(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        rusqlite::params![run_id, expired],
    )?;
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'requested'",
        rusqlite::params![
            "adopt:cancel:cancellation-target:requested-timeout",
            expired
        ],
    )?;

    let runtime = CountingKillRuntime(std::sync::atomic::AtomicUsize::new(0));
    assert_eq!(
        crate::automations::cancellation::reconcile_expired_cancellations(
            &conn,
            &runtime,
            reconciled_at,
        )
        .map_err(anyhow::Error::msg)?,
        1
    );
    assert_eq!(
        runtime.0.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only timeout authority may stop the expired run"
    );
    let states: (String, String, String, String) = conn.query_row(
        "SELECT c.state, r.status, o.state, a.state
         FROM automation_cancellations AS c
         JOIN automation_runs AS r ON r.id = c.run_id
         JOIN automation_occurrences AS o ON o.id = r.occurrence_id
         JOIN automation_attempts AS a ON a.id = c.attempt_id
         WHERE c.adoption_key = ?1",
        ["adopt:cancel:cancellation-target:requested-timeout"],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(
        states,
        (
            "rejected".into(),
            "failed".into(),
            "failed".into(),
            "timed_out".into()
        )
    );
    drop(conn);

    let replay = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(replay.status, 422, "{}", replay.body);
    assert!(
        replay.body.contains(r#""code":"ILLEGAL_TRANSITION""#),
        "{}",
        replay.body
    );
    assert_eq!(runtime.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn replayed_requested_cancellation_defers_to_timeout_authority() -> anyhow::Result<()> {
    struct CountingKillRuntime(std::sync::atomic::AtomicUsize);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:replay-timeout",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash before durable stop ownership")
    })));
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }))
    .is_err());

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let expired = (UtcTime::now() - jiff::SignedDuration::from_secs(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        rusqlite::params![run_id, expired],
    )?;
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'requested'",
        rusqlite::params!["adopt:cancel:cancellation-target:replay-timeout", expired],
    )?;
    drop(conn);

    let runtime = CountingKillRuntime(std::sync::atomic::AtomicUsize::new(0));
    let replay = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(replay.status, 422, "{}", replay.body);
    assert!(
        replay.body.contains(r#""code":"ILLEGAL_TRANSITION""#),
        "{}",
        replay.body
    );
    assert_eq!(
        runtime.0.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the replay must route the stop through timeout authority"
    );
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let states: (String, String, String, String) = conn.query_row(
        "SELECT c.state, r.status, o.state, a.state
         FROM automation_cancellations AS c
         JOIN automation_runs AS r ON r.id = c.run_id
         JOIN automation_occurrences AS o ON o.id = r.occurrence_id
         JOIN automation_attempts AS a ON a.id = c.attempt_id
         WHERE c.adoption_key = ?1",
        ["adopt:cancel:cancellation-target:replay-timeout"],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(
        states,
        (
            "rejected".into(),
            "failed".into(),
            "failed".into(),
            "timed_out".into()
        )
    );
    Ok(())
}

#[test]
fn stale_cancellation_executor_cannot_fence_timeout_recovery() -> anyhow::Result<()> {
    #[derive(Clone)]
    struct CountingKillRuntime(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:stale-executor",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let (paused_tx, paused_rx) = std::sync::mpsc::sync_channel(0);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
    let home = temp_dir.path().to_path_buf();
    let executor_body = body.clone();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executor_runtime = CountingKillRuntime(calls.clone());
    let executor = std::thread::spawn(move || {
        crate::automations::cancellation::set_stop_fence_clock_test_hook(Some(Box::new(|| {
            UtcTime::now() + jiff::SignedDuration::from_secs(31)
        })));
        crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(
            move || {
                paused_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            },
        )));
        post_cancellation(&home, &executor_body, &executor_runtime)
    });
    paused_rx.recv()?;

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let reconciled_at = UtcTime::now();
    let expired = (reconciled_at - jiff::SignedDuration::from_secs(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        rusqlite::params![run_id, expired],
    )?;
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'requested'",
        rusqlite::params!["adopt:cancel:cancellation-target:stale-executor", expired],
    )?;
    let timeout_runtime = CountingKillRuntime(calls.clone());
    assert_eq!(
        crate::automations::cancellation::reconcile_expired_cancellations(
            &conn,
            &timeout_runtime,
            reconciled_at,
        )
        .map_err(anyhow::Error::msg)?,
        1
    );
    resume_tx.send(())?;
    let stale_response = executor
        .join()
        .map_err(|_| anyhow::anyhow!("stale cancellation executor panicked"))??;
    assert_eq!(stale_response.status, 422, "{}", stale_response.body);
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the stale cancellation executor must not issue a second stop"
    );
    let cancellation_fences: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_stop_fences
         WHERE run_id = ?1 AND owner = 'cancellation'",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(cancellation_fences, 0);
    let states: (String, String) = conn.query_row(
        "SELECT r.status, a.state
         FROM automation_runs AS r
         JOIN automation_attempts AS a ON a.run_id = r.id
         WHERE r.id = ?1",
        [&run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(states, ("failed".into(), "timed_out".into()));
    Ok(())
}

#[test]
fn paused_cancellation_executor_rechecks_deadline_before_stop_ownership() -> anyhow::Result<()> {
    #[derive(Clone)]
    struct CountingKillRuntime(std::sync::Arc<std::sync::atomic::AtomicUsize>);

    impl SessionRuntime for CountingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:paused-deadline",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let (paused_tx, paused_rx) = std::sync::mpsc::sync_channel(0);
    let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(0);
    let home = temp_dir.path().to_path_buf();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let executor_runtime = CountingKillRuntime(calls.clone());
    let executor = std::thread::spawn(move || {
        crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(
            move || {
                paused_tx.send(()).unwrap();
                resume_rx.recv().unwrap();
            },
        )));
        post_cancellation(&home, &body, &executor_runtime)
    });
    paused_rx.recv()?;

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let expired = (UtcTime::now() - jiff::SignedDuration::from_secs(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_runs SET timeout_at = ?2 WHERE id = ?1",
        rusqlite::params![run_id, expired],
    )?;
    resume_tx.send(())?;
    let response = executor
        .join()
        .map_err(|_| anyhow::anyhow!("paused cancellation executor panicked"))??;
    assert_eq!(response.status, 422, "{}", response.body);
    assert!(
        response.body.contains(r#""code":"ILLEGAL_TRANSITION""#),
        "{}",
        response.body
    );
    assert_eq!(
        calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the resumed executor must route the stop through timeout authority"
    );
    let states: (String, String, String, String) = conn.query_row(
        "SELECT c.state, r.status, o.state, a.state
         FROM automation_cancellations AS c
         JOIN automation_runs AS r ON r.id = c.run_id
         JOIN automation_occurrences AS o ON o.id = r.occurrence_id
         JOIN automation_attempts AS a ON a.id = c.attempt_id
         WHERE c.adoption_key = ?1",
        ["adopt:cancel:cancellation-target:paused-deadline"],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    assert_eq!(
        states,
        (
            "rejected".into(),
            "failed".into(),
            "failed".into(),
            "timed_out".into()
        )
    );
    Ok(())
}

#[test]
fn scheduler_failure_simulation_persists_loop_state_for_restart_recovery() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let request = serde_json::json!({
        "loopId": "loop-persistent",
        "jobId": "job-persistent-loop",
        "currentNodeId": "compute-primary",
        "requiredCapabilities": ["gpu"],
        "loopResumable": true,
        "nodes": [
            {
                "nodeId": "compute-primary",
                "role": "compute_executor",
                "available": false,
                "capabilities": ["gpu"],
                "queuePressure": 4,
                "queuedJobIds": ["job-persistent-loop", "job-followup"]
            },
            {
                "nodeId": "compute-fallback",
                "role": "compute_executor",
                "available": true,
                "capabilities": ["gpu"],
                "queuePressure": 0,
                "queuedJobIds": []
            }
        ]
    });
    let redispatch = handle_request_with_body(
        "POST",
        "/api/v1/scheduler/redispatch",
        temp_dir.path(),
        None,
        Some(&request.to_string()),
    )?;
    assert_eq!(redispatch.status, 202);

    let recovered = handle_request(
        "GET",
        "/api/v1/scheduler/loops/loop-persistent",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(recovered.status, 200);
    let body: serde_json::Value = serde_json::from_str(&recovered.body)?;
    assert_eq!(body["loopId"], "loop-persistent");
    assert_eq!(body["state"], "redispatched");
    assert_eq!(body["jobId"], "job-persistent-loop");
    assert!(body["decisionId"].as_str().unwrap().starts_with("sched_"));
    assert_eq!(body["target"]["nodeId"], "compute-fallback");
    assert_eq!(body["preservedSubqueue"]["nodeId"], "compute-primary");
    assert_eq!(
        body["preservedSubqueue"]["jobIds"],
        serde_json::json!(["job-persistent-loop", "job-followup"])
    );
    assert_eq!(body["nodeAvailability"][0]["available"], false);
    Ok(())
}

#[test]
fn cancellation_rejects_a_stale_attempt_without_corrupting_runtime_correlation(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:stale-attempt",
        &run_id,
        "attempt-stale",
        &session_id,
        "stale attempt",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_rejected_cancellation_preserves_live_attempt(
        temp_dir.path(),
        rejected,
        &run_id,
        &attempt_id,
        &session_id,
    )
}

#[test]
fn cancellation_rejects_a_stale_runtime_correlation_without_corrupting_attempt(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:stale-runtime",
        &run_id,
        &attempt_id,
        "session-stale",
        "stale runtime correlation",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_rejected_cancellation_preserves_live_attempt(
        temp_dir.path(),
        rejected,
        &run_id,
        &attempt_id,
        &session_id,
    )
}

#[test]
fn cancellation_rejects_a_stale_run_without_corrupting_attempt_or_runtime_correlation(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:stale-run",
        "run-stale",
        &attempt_id,
        &session_id,
        "stale run",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_rejected_cancellation_preserves_live_attempt(
        temp_dir.path(),
        rejected,
        &run_id,
        &attempt_id,
        &session_id,
    )
}

#[test]
fn cancellation_persists_its_lifecycle_and_survives_definition_tombstone() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let tombstone_body = json!({
        "action": "coven.automations.definition.tombstone.v1",
        "adoptionKey": "adopt:tombstone:cancellation-target:0002",
        "expectedRevision": 1,
        "id": "cancellation-target"
    })
    .to_string();
    let tombstoned = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&tombstone_body),
    )?;
    assert_eq!(tombstoned.status, 200, "{}", tombstoned.body);

    let cancel_body = cancellation_body(
        "adopt:cancel:cancellation-target:0003",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let cancelled = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&cancel_body),
    )?;
    assert_eq!(cancelled.status, 200, "{}", cancelled.body);
    let cancelled: Value = serde_json::from_str(&cancelled.body)?;
    let payload = &cancelled["event"]["payload"];
    assert_eq!(payload["runId"], run_id);
    assert_eq!(payload["attemptId"], attempt_id);
    assert_eq!(payload["status"], "cancelled");
    assert_eq!(
        payload["cancellation"]["requestedBy"]["principalId"],
        "operator:aria"
    );
    assert_eq!(payload["cancellation"]["scope"], "run");
    assert_eq!(
        payload["cancellation"]["reason"],
        "operator requested shutdown"
    );
    assert!(payload["cancellation"]["requestedAt"].is_string());
    assert!(payload["cancellation"]["acknowledgedAt"].is_string());
    assert!(payload["cancellation"]["reconciledAt"].is_string());
    let requested_at = payload["cancellation"]["requestedAt"]
        .as_str()
        .context("cancellation must persist requestedAt")?;
    let acknowledged_at = payload["cancellation"]["acknowledgedAt"]
        .as_str()
        .context("cancellation must persist acknowledgedAt")?;
    let reconciled_at = payload["cancellation"]["reconciledAt"]
        .as_str()
        .context("cancellation must persist reconciledAt")?;
    assert!(
        crate::timestamp::parse_rfc3339(requested_at)?
            <= crate::timestamp::parse_rfc3339(acknowledged_at)?
            && crate::timestamp::parse_rfc3339(acknowledged_at)?
                <= crate::timestamp::parse_rfc3339(reconciled_at)?,
        "cancellation lifecycle timestamps must be persisted in requested → acknowledged → reconciled order"
    );

    let replayed = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&cancel_body),
    )?;
    assert_eq!(replayed.status, 200, "{}", replayed.body);
    let replayed: Value = serde_json::from_str(&replayed.body)?;
    let replayed_cancellation = &replayed["event"]["payload"]["cancellation"];
    assert_eq!(replayed_cancellation["requestedAt"], requested_at);
    assert_eq!(replayed_cancellation["acknowledgedAt"], acknowledged_at);
    assert_eq!(replayed_cancellation["reconciledAt"], reconciled_at);

    let history = cancellation_history(temp_dir.path())?;
    let persisted_history = &history["event"]["payload"]["runs"][0]["cancellation"];
    assert_eq!(persisted_history["status"], "cancelled");
    assert_eq!(persisted_history["scope"], "run");
    assert_eq!(
        persisted_history["requestedBy"]["principalId"],
        "operator:aria"
    );
    assert_eq!(persisted_history["reason"], "operator requested shutdown");
    assert_eq!(persisted_history["requestedAt"], requested_at);
    assert_eq!(persisted_history["acknowledgedAt"], acknowledged_at);
    assert_eq!(persisted_history["reconciledAt"], reconciled_at);

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let persisted_adoptions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_command_adoptions
         WHERE adoption_key = 'adopt:cancel:cancellation-target:0003'
           AND command = 'run.cancel.v1'
           AND automation_id = ?1
           AND outcome = 'committed'",
        ["cancellation-target"],
        |row| row.get(0),
    )?;
    assert_eq!(
        persisted_adoptions, 1,
        "the cancellation request must have exactly one durable adopted lifecycle record"
    );
    let persisted_response: String = conn.query_row(
        "SELECT response_json FROM automation_command_adoptions
         WHERE adoption_key = 'adopt:cancel:cancellation-target:0003'",
        [],
        |row| row.get(0),
    )?;
    let persisted_response: Value = serde_json::from_str(&persisted_response)?;
    let persisted_cancellation = &persisted_response["result"]["cancellation"];
    assert_eq!(persisted_cancellation["requestedAt"], requested_at);
    assert_eq!(persisted_cancellation["acknowledgedAt"], acknowledged_at);
    assert_eq!(persisted_cancellation["reconciledAt"], reconciled_at);
    assert_eq!(
        persisted_cancellation["requestedBy"]["principalId"],
        "operator:aria"
    );
    assert_eq!(persisted_cancellation["scope"], "run");
    assert_eq!(
        persisted_cancellation["reason"],
        "operator requested shutdown"
    );
    assert!(
        !store::update_session_terminal_if_active(
            &conn,
            &session_id,
            "completed",
            Some(0),
            &current_timestamp(),
        )?,
        "a completion observed after cancellation must not rewrite its terminal session"
    );
    assert_eq!(
        crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
            .map_err(anyhow::Error::msg)?,
        crate::automations::runner::SettlementReport::default(),
        "a losing completion observation must not settle the cancelled run again"
    );

    let history_body = json!({
        "action": "coven.automations.runs",
        "id": "cancellation-target"
    })
    .to_string();
    let history = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&history_body),
    )?;
    let history: Value = serde_json::from_str(&history.body)?;
    let run = &history["event"]["payload"]["runs"][0];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["status"], "cancelled");
    assert_eq!(run["attempts"].as_array().map(Vec::len), Some(1));
    assert_eq!(run["attempts"][0]["id"], attempt_id);
    assert_eq!(run["attempts"][0]["state"], "cancelled");
    assert_eq!(run["attempts"][0]["failureClass"], "cancelled");
    let terminal_attempts: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_attempts
         WHERE run_id = ?1
           AND state IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'ambiguous')",
        [&run_id],
        |row| row.get(0),
    )?;
    let terminal_runs: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_runs
         WHERE id = ?1
           AND status IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'ambiguous')",
        [&run_id],
        |row| row.get(0),
    )?;
    let terminal_sessions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sessions
         WHERE id = ?1
           AND status IN ('completed', 'failed', 'cancelled', 'killed', 'idle')",
        [&session_id],
        |row| row.get(0),
    )?;
    assert_eq!(terminal_attempts, 1, "exactly one attempt may terminalize");
    assert_eq!(terminal_runs, 1, "exactly one run may terminalize");
    assert_eq!(
        terminal_sessions, 1,
        "exactly one session terminal evidence is allowed"
    );
    Ok(())
}

#[test]
fn completion_wins_over_late_cancellation_without_rewriting_terminal_evidence() -> anyhow::Result<()>
{
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let completed_at = current_timestamp();
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert!(
        store::update_session_terminal_if_active(
            &conn,
            &session_id,
            "completed",
            Some(0),
            &completed_at,
        )?,
        "the first completion observation must terminalize the running session"
    );
    assert_eq!(
        crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
            .map_err(anyhow::Error::msg)?
            .succeeded,
        1
    );
    drop(conn);

    let body = cancellation_body(
        "adopt:cancel:cancellation-target:completion-won",
        &run_id,
        &attempt_id,
        &session_id,
        "too late to cancel",
    );
    let rejected = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(
        rejected.status, 422,
        "ILLEGAL_TRANSITION is pinned to HTTP 422 by the frozen v1 error map: {}",
        rejected.body
    );

    let history = cancellation_history(temp_dir.path())?;
    let run = &history["event"]["payload"]["runs"][0];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["attempts"].as_array().map(Vec::len), Some(1));
    assert_eq!(run["attempts"][0]["id"], attempt_id);
    assert_eq!(run["attempts"][0]["state"], "succeeded");
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let terminal_attempts: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_attempts
         WHERE run_id = ?1
           AND state IN ('succeeded', 'failed', 'cancelled', 'timed_out', 'ambiguous')",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(
        terminal_attempts, 1,
        "a losing cancel observation must not create another terminal attempt"
    );
    assert!(
        !store::update_session_terminal_if_active(
            &conn,
            &session_id,
            "cancelled",
            None,
            &current_timestamp(),
        )?,
        "a later cancellation observation must not rewrite completion"
    );
    Ok(())
}

#[test]
fn completion_during_an_unconfirmed_stop_rejects_and_releases_the_cancellation(
) -> anyhow::Result<()> {
    struct CompletingKillRuntime {
        home: std::path::PathBuf,
        session_id: String,
    }

    impl SessionRuntime for CompletingKillRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }

        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _: &str) -> Result<()> {
            let conn = store::open_store(&store_path(&self.home))?;
            assert!(store::update_session_terminal_if_active(
                &conn,
                &self.session_id,
                "completed",
                Some(0),
                &current_timestamp(),
            )?);
            anyhow::bail!("runtime stop lost to terminal completion")
        }
    }

    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:completion-during-stop",
        &run_id,
        &attempt_id,
        &session_id,
        "operator requested shutdown",
    );
    let runtime = CompletingKillRuntime {
        home: temp_dir.path().to_path_buf(),
        session_id,
    };
    let rejected = post_cancellation(temp_dir.path(), &body, &runtime)?;
    assert_eq!(rejected.status, 422, "{}", rejected.body);
    assert!(
        rejected.body.contains(r#""code":"ILLEGAL_TRANSITION""#),
        "{}",
        rejected.body
    );
    let replayed = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(replayed.status, 422, "{}", replayed.body);

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let state: String = conn.query_row(
        "SELECT state FROM automation_cancellations WHERE run_id = ?1",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(state, "rejected");
    let reservations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_command_reservations
         WHERE adoption_key = 'adopt:cancel:cancellation-target:completion-during-stop'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(reservations, 0);
    Ok(())
}

#[test]
fn cancellation_with_unconfirmed_runtime_stop_enters_recovery_without_retry() -> anyhow::Result<()>
{
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:unconfirmed-stop",
        &run_id,
        &attempt_id,
        &session_id,
        "runtime has stopped responding",
    );
    let response = post_cancellation(temp_dir.path(), &body, &UnconfirmedCancellationStopRuntime)?;
    assert_eq!(response.status, 200, "{}", response.body);
    let response: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        response["event"]["payload"]["status"], "recovery_required",
        "an unconfirmed stop must remain explainably recoverable, not be reported cancelled"
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let lifecycle: (
        String,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
    ) = conn.query_row(
        "SELECT o.state, a.state, a.failure_class, a.state_reason, r.status, s.status
             FROM automation_occurrences AS o
             JOIN automation_runs AS r ON r.occurrence_id = o.id
             JOIN automation_attempts AS a ON a.run_id = r.id
             JOIN sessions AS s ON s.id = r.session_id
             WHERE r.id = ?1",
        [&run_id],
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
    )?;
    assert_eq!(lifecycle.0, "recovery_required");
    assert_eq!(lifecycle.1, "ambiguous");
    assert_eq!(lifecycle.2.as_deref(), Some("ambiguous_evidence"));
    assert_eq!(
        lifecycle.3.as_deref(),
        Some("cancellation stop was not confirmed")
    );
    assert_eq!(lifecycle.4, "running");
    assert_eq!(lifecycle.5, "running");
    let attempts: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(
        attempts, 1,
        "unconfirmed cancellation must not schedule an automatic retry even when retry is configured"
    );
    let timeout_failures = crate::automations::runner::enforce_run_timeouts(
        &conn,
        &NoopSessionRuntime,
        UtcTime::now() + jiff::SignedDuration::from_mins(31),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(
        timeout_failures.is_empty(),
        "recovery-required work must not be stopped again by timeout enforcement"
    );
    assert!(store::update_session_terminal_if_active(
        &conn,
        &session_id,
        "completed",
        Some(0),
        &current_timestamp(),
    )?);
    let settlement = crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
        .map_err(anyhow::Error::msg)?;
    assert_eq!(settlement.failed, 1);
    let reconciled: (String, String, String, Option<String>, Option<String>) = conn.query_row(
        "SELECT o.state, a.state, r.status, a.settled_at, r.finished_at
         FROM automation_occurrences AS o
         JOIN automation_runs AS r ON r.occurrence_id = o.id
         JOIN automation_attempts AS a ON a.run_id = r.id
         WHERE r.id = ?1",
        [&run_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    assert_eq!(reconciled.0, "failed");
    assert_eq!(
        reconciled.1, "ambiguous",
        "later evidence must not rewrite the immutable ambiguous attempt"
    );
    assert_eq!(reconciled.2, "failed");
    assert_eq!(
        reconciled.3, reconciled.4,
        "ambiguous receipt correlation requires one terminal settlement timestamp"
    );
    Ok(())
}

#[test]
fn v1_definition_validation_responses_and_adoptions_do_not_expose_secret_values(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let base_definition = |id: &str| {
        json!({
            "schemaVersion": 1,
            "id": id,
            "name": "Secret-free validation",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must not be stored."
        })
    };
    let cases = [
        (
            "retryable-class",
            "SECRET_RETRYABLE_CLASS must not escape",
            {
                let mut definition = base_definition("secret-retryable-class");
                definition["retry"] = json!({
                    "maxAttempts": 2,
                    "backoffPolicy": "none",
                    "retryableClasses": ["SECRET_RETRYABLE_CLASS must not escape"]
                });
                definition
            },
        ),
        (
            "union-discriminator",
            "SECRET_UNION_DISCRIMINATOR must not escape",
            {
                let mut definition = base_definition("secret-union-discriminator");
                definition["action"] = json!({
                    "variant": "SECRET_UNION_DISCRIMINATOR must not escape",
                    "version": 1
                });
                definition
            },
        ),
        ("timezone", "SECRET_TIMEZONE must not escape", {
            let mut definition = base_definition("secret-timezone");
            definition["timezone"] = json!("SECRET_TIMEZONE must not escape");
            definition
        }),
        ("rrule", "SECRET_RRULE_VALUE", {
            let mut definition = base_definition("secret-rrule");
            definition["rrule"] = json!("FREQ=DAILY;BYHOUR=SECRET_RRULE_VALUE");
            definition
        }),
    ];

    for (case, secret, invalid_definition) in cases {
        for command_kind in ["create", "revise"] {
            let target_id = format!("secret-free-{command_kind}-{case}");
            let mut definition = invalid_definition.clone();
            definition["id"] = json!(target_id);

            if command_kind == "revise" {
                let setup = json!({
                    "action": "coven.automations.definition.create.v1",
                    "adoptionKey": format!("adopt:create:secret-free-setup-{case}:0001"),
                    "definition": base_definition(&target_id)
                })
                .to_string();
                let response = handle_request_with_body(
                    "POST",
                    "/api/v1/actions",
                    temp_dir.path(),
                    None,
                    Some(&setup),
                )?;
                assert_eq!(response.status, 200, "{case}: {}", response.body);
            }

            let adoption_key = format!("adopt:{command_kind}:secret-free-{case}:0001");
            let mut request = json!({
                "action": format!(
                    "coven.automations.definition.{command_kind}.v1"
                ),
                "adoptionKey": adoption_key,
                "definition": definition
            });
            if command_kind == "revise" {
                request["expectedRevision"] = json!(1);
            }
            let request = request.to_string();

            let first = handle_request_with_body(
                "POST",
                "/api/v1/actions",
                temp_dir.path(),
                None,
                Some(&request),
            )?;
            assert_eq!(first.status, 400, "{command_kind} {case}: {}", first.body);
            let first_body: Value = serde_json::from_str(&first.body)?;
            assert_eq!(
                first_body["error"]["code"], "VALIDATION_FAILED",
                "{command_kind} {case}"
            );
            assert_eq!(
                first_body["error"]["message"], "automation definition failed validation",
                "{command_kind} {case}"
            );
            assert!(
                !first.body.contains(secret),
                "{command_kind} {case}: {}",
                first.body
            );
            assert!(
                !first.body.contains("CAPABILITY_UNSUPPORTED"),
                "{command_kind} {case}: {}",
                first.body
            );

            let replay = handle_request_with_body(
                "POST",
                "/api/v1/actions",
                temp_dir.path(),
                None,
                Some(&request),
            )?;
            assert_eq!(replay.status, 400, "{command_kind} {case}: {}", replay.body);
            assert_eq!(
                replay.body, first.body,
                "{command_kind} {case} replay changed"
            );
            assert!(
                !replay.body.contains(secret),
                "{command_kind} {case}: {}",
                replay.body
            );

            let conn = store::open_store(&store_path(temp_dir.path()))?;
            let adoption_json: String = conn.query_row(
                "SELECT response_json
                 FROM automation_command_adoptions
                 WHERE adoption_key = ?1",
                [&adoption_key],
                |row| row.get(0),
            )?;
            assert!(
                !adoption_json.contains(secret),
                "{command_kind} {case}: {adoption_json}"
            );
            assert!(
                adoption_json.contains("automation definition failed validation"),
                "{command_kind} {case}: {adoption_json}"
            );
        }
    }

    Ok(())
}

#[test]
fn malformed_versioned_commands_reserve_their_adoption_keys() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let adoption_key = "adopt:create:malformed-shape:0001";
    let malformed = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": adoption_key,
        "definition": []
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&malformed),
    )?;
    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"VALIDATION_FAILED""#));

    let corrected = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": adoption_key,
        "definition": {
            "schemaVersion": 1,
            "id": "malformed-shape",
            "name": "Corrected",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must use a new adoption key."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&corrected),
    )?;
    assert_eq!(response.status, 409);
    assert!(response
        .body
        .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#));
    assert!(response.body.contains(r#""committedOutcome":"rejected""#));
    Ok(())
}

#[test]
fn chat_context_admission_receipt_retry_cannot_create_an_input_receipt() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    insert_test_session(temp.path(), "session-1")?;
    let before = std::fs::read(store_path(temp.path()))?;
    let runtime = RecordingRuntime::default();
    let mut intent = crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
    intent["expectedReceipt"] = json!({
        "receiptId": "receipt:never-issued",
        "sessionId": "session-1",
        "manifestDigest": intent["manifestDigest"],
        "bindingDigest": intent["manifest"]["identity"]["bindingDigest"]
    });
    let body = json!({"data": "hello", "contextAdmission": intent}).to_string();
    for _ in 0..2 {
        let response = handle_request_with_runtime(
            "POST",
            "/api/v1/sessions/session-1/input",
            temp.path(),
            None,
            Some(&body),
            &runtime,
        )?;
        assert_eq!(response.status, 503, "{}", response.body);
        assert!(response.body.contains("chat_context_receipt_unavailable"));
        assert!(!response.body.contains(r#""accepted":true"#));
    }
    let altered = body.replace("\"data\":\"hello\"", "\"data\":\"changed\"");
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp.path(),
        None,
        Some(&altered),
        &runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert!(response.body.contains("manifest.promptDigest"));
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/other/input",
        temp.path(),
        None,
        Some(&body),
        &runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert!(response.body.contains("expectedReceipt.sessionId"));
    assert!(runtime.inputs.borrow().is_empty());
    assert_eq!(std::fs::read(store_path(temp.path()))?, before);
    Ok(())
}

#[test]
fn adopted_root_launch_maintenance_lock_commits_no_evidence() -> anyhow::Result<()> {
    // O3 opens the ledger for replay/conflict resolution before mutable
    // maintenance admission, but a maintenance denial must still commit
    // neither a session nor an adoption.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(init.success());
    let gate = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let owner = gate.acquire_owner("cave-delete", None)?;

    let (response, runtime) =
        run_bound_launch(&temp_dir, &project_root, "sage", root_binding("sage"))?;

    assert_eq!(response.status, 423, "{}", response.body);
    assert!(response.body.contains(r#""code":"maintenance_locked""#));
    assert!(runtime.launches.borrow().is_empty());
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert!(store::list_sessions(&conn)?.is_empty());
    assert_eq!(adoption_row_count(temp_dir.path())?, 0);
    owner.release()?;
    Ok(())
}

#[test]
fn adopted_launch_first_root_and_child_commit_once() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();

    let root_body = adopted_launch_body(&project_root, "cody", root_binding("cody"), "launch-root");
    let root = post_adopted_launch(temp.path(), &root_body, &runtime)?;
    assert_eq!(root.status, 201, "{}", root.body);
    let root_record: Value = serde_json::from_str(&root.body)?;
    assert_eq!(root_record["status"], "running");

    let mut child = child_binding(
        "sage",
        root_record["id"].as_str().expect("root session id"),
        "graph-1",
        "node-1",
        "attempt-1",
    );
    child["attemptId"] = json!("attempt-child");
    let mut child_body = adopted_launch_body(&project_root, "sage", child, "launch-child");
    child_body["callerFamiliarId"] = json!("cody");
    let child = post_adopted_launch(temp.path(), &child_body, &runtime)?;
    assert_eq!(child.status, 201, "{}", child.body);
    let child_record: Value = serde_json::from_str(&child.body)?;
    assert_eq!(child_record["status"], "running");
    assert_ne!(root_record["id"], child_record["id"]);

    let conn = store::open_store(&store_path(temp.path()))?;
    assert_eq!(store::list_sessions(&conn)?.len(), 2);
    assert_eq!(adoption_row_count(temp.path())?, 2);
    assert_eq!(runtime.launches.borrow().len(), 2);
    assert_eq!(crate::coven_calls::load_calls(temp.path())?.len(), 1);

    let replay = post_adopted_launch(temp.path(), &child_body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["id"],
        child_record["id"]
    );
    assert_eq!(runtime.launches.borrow().len(), 2);
    assert_eq!(crate::coven_calls::load_calls(temp.path())?.len(), 1);
    Ok(())
}

#[test]
fn adopted_launch_into_a_root_a_dispatch_holds_is_refused_and_stays_retryable() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let holder =
        crate::dispatch::hold_for_tests(temp.path(), &project_root, "req-1", "sage", "cody")?;
    let body = adopted_launch_body(&project_root, "cody", root_binding("cody"), "launch-root");

    let refused = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(refused.status, 409, "{}", refused.body);
    let error: Value = serde_json::from_str(&refused.body)?;
    assert_eq!(error["error"]["code"], "project_root_reserved");
    assert_eq!(error["error"]["details"]["sessionId"], holder);
    assert_eq!(error["error"]["details"]["requestId"], "req-1");
    assert!(runtime.launches.borrow().is_empty());
    assert_eq!(adoption_row_count(temp.path())?, 0);

    // The adoption key was never used, so the retry after the dispatch
    // ends is a first attempt rather than a replay or a conflict.
    let conn = store::open_store(&store_path(temp.path()))?;
    store::update_session_status(&conn, &holder, "completed", Some(0), &current_timestamp())?;
    let admitted = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(admitted.status, 201, "{}", admitted.body);
    assert_eq!(runtime.launches.borrow().len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_sequential_replay_returns_current_persisted_session() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "sequential-replay",
    );

    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);
    let first_body: Value = serde_json::from_str(&first.body)?;
    let id = first_body["id"].as_str().expect("session id");
    let conn = store::open_store(&store_path(temp.path()))?;
    store::update_session_status(&conn, id, "completed", Some(0), &current_timestamp())?;

    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    let replay_body: Value = serde_json::from_str(&replay.body)?;
    assert_eq!(replay_body["id"], first_body["id"]);
    assert_eq!(replay_body["status"], "completed");
    assert_eq!(runtime.launches.borrow().len(), 1);
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_snapshot_precheck_replays_exact_winner_and_fresh_conflict() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding = root_binding("sage");
    let body = adopted_launch_body(&project_root, "sage", binding.clone(), "snapshot-precheck");
    let adoption = body["requestAdoption"].clone();
    let hook_home = temp.path().to_path_buf();
    let hook_project = project_root.clone();
    let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_observed = std::sync::Arc::clone(&hook_ran);
    let _hook = LaunchAdoptionKeyMissHookGuard::install(move || {
        hook_observed.store(true, std::sync::atomic::Ordering::SeqCst);
        persist_committed_adopted_session(
            &hook_home,
            "snapshot-precheck-winner",
            &hook_project,
            "created",
            &current_timestamp(),
            &binding,
            &adoption,
        )
        .expect("commit exact winner between launch-adoption reads");
        std::fs::write(hook_home.join("familiars.toml"), "")
            .expect("make mutable admission fail after the concurrent commit");
    });
    let runtime = ConcurrentRecordingRuntime::default();

    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert!(hook_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(replay.status, 200, "{}", replay.body);
    let replay_body: Value = serde_json::from_str(&replay.body)?;
    assert_eq!(replay_body["id"], "snapshot-precheck-winner");
    assert_eq!(replay_body["status"], "created");
    assert_eq!(runtime.launch_count(), 0);

    let conn = store::open_store(&store_path(temp.path()))?;
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);

    let mut nonidentical = body;
    nonidentical["requestAdoption"]["key"] = json!("snapshot-precheck-other-key");
    let conflict = post_adopted_launch(temp.path(), &nonidentical, &runtime)?;
    assert_adoption_error(
        &conflict,
        409,
        "request_adoption_conflict",
        "executionBinding.attemptId",
    )?;
    assert_eq!(runtime.launch_count(), 0);
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_runtime_retains_maintenance_writer_until_explicit_release() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    assert!(maintenance.status()?.writers.is_empty());
    let runtime = RetainingWriterRuntime::default();
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "retained-maintenance-writer",
    );

    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);
    let first_body: Value = serde_json::from_str(&first.body)?;
    assert_eq!(runtime.launch_count(), 1);
    let retained_status = maintenance.status()?;
    assert_eq!(retained_status.writers.len(), 1);
    assert_eq!(
        retained_status.writers[0].id,
        format!(
            "daemon-session-{}",
            first_body["id"].as_str().context("first session id")?
        )
    );
    assert_eq!(retained_status.writers[0].kind, "session");

    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["id"],
        first_body["id"]
    );
    assert_eq!(runtime.launch_count(), 1);
    let replay_status = maintenance.status()?;
    assert_eq!(replay_status.writers.len(), 1);
    assert_eq!(
        replay_status.writers[0].generation,
        retained_status.writers[0].generation
    );
    assert_eq!(replay_status.writers[0].id, retained_status.writers[0].id);
    assert_eq!(
        replay_status.writers[0].kind,
        retained_status.writers[0].kind
    );

    runtime.release_writer()?;
    assert!(maintenance.status()?.writers.is_empty());
    let owner = maintenance.acquire_owner("after-retained-writer", None)?;
    owner.assert_held()?;
    owner.release()?;
    Ok(())
}

#[test]
fn adopted_launch_transaction_replay_releases_acquired_maintenance_writer() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let binding = root_binding("sage");
    let body = adopted_launch_body(&project_root, "sage", binding.clone(), "transaction-replay");
    let adoption = body["requestAdoption"].clone();
    let hook_home = temp.path().to_path_buf();
    let hook_project = project_root.clone();
    let hook_maintenance = maintenance.clone();
    let writer_observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_writer_observed = std::sync::Arc::clone(&writer_observed);
    let _hook = AdoptedLaunchMaintenanceAcquiredHookGuard::install(move || {
        let status = hook_maintenance
            .status()
            .expect("inspect acquired maintenance writer");
        assert_eq!(status.writers.len(), 1);
        hook_writer_observed.store(true, std::sync::atomic::Ordering::SeqCst);
        persist_committed_adopted_session(
            &hook_home,
            "transaction-replay-winner",
            &hook_project,
            "created",
            &current_timestamp(),
            &binding,
            &adoption,
        )
        .expect("commit transaction-time replay winner");
    });
    let runtime = ConcurrentRecordingRuntime::default();

    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(response.status, 200, "{}", response.body);
    assert!(writer_observed.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(runtime.launch_count(), 0);
    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "transaction-replay-winner")?
        .context("transaction replay winner")?;
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?,
        serde_json::to_value(&stored)?
    );
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert!(maintenance.status()?.writers.is_empty());
    let owner = maintenance.acquire_owner("after-transaction-replay", None)?;
    owner.assert_held()?;
    owner.release()?;
    Ok(())
}

#[test]
fn adopted_launch_transaction_conflict_releases_acquired_maintenance_writer() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "transaction-conflict",
    );
    let mut winner_binding = root_binding("sage");
    winner_binding["requestDigest"] = json!(digest('f'));
    let winner_adoption = request_adoption("transaction-conflict", &digest('f'));
    let hook_home = temp.path().to_path_buf();
    let hook_project = project_root.clone();
    let hook_maintenance = maintenance.clone();
    let _hook = AdoptedLaunchMaintenanceAcquiredHookGuard::install(move || {
        assert_eq!(
            hook_maintenance
                .status()
                .expect("inspect acquired maintenance writer")
                .writers
                .len(),
            1
        );
        persist_committed_adopted_session(
            &hook_home,
            "transaction-conflict-winner",
            &hook_project,
            "created",
            &current_timestamp(),
            &winner_binding,
            &winner_adoption,
        )
        .expect("commit transaction-time conflict winner");
    });
    let runtime = ConcurrentRecordingRuntime::default();

    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;
    assert_eq!(runtime.launch_count(), 0);
    let conn = store::open_store(&store_path(temp.path()))?;
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert!(maintenance.status()?.writers.is_empty());
    let owner = maintenance.acquire_owner("after-transaction-conflict", None)?;
    owner.assert_held()?;
    owner.release()?;
    Ok(())
}

#[test]
fn adopted_launch_concurrent_exact_requests_create_and_launch_once() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "concurrent-replay",
    );
    let home = temp.path().to_path_buf();
    let runtime = std::sync::Arc::new(ConcurrentRecordingRuntime::default());
    let start = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let home = home.clone();
        let body = body.clone();
        let runtime = std::sync::Arc::clone(&runtime);
        let start = std::sync::Arc::clone(&start);
        threads.push(std::thread::spawn(
            move || -> anyhow::Result<ApiResponse> {
                start.wait();
                post_adopted_launch(&home, &body, runtime.as_ref())
            },
        ));
    }
    start.wait();
    let responses = threads
        .into_iter()
        .map(|thread| thread.join().expect("adopted launch thread"))
        .collect::<anyhow::Result<Vec<_>>>()?;

    let mut statuses = responses
        .iter()
        .map(|response| response.status)
        .collect::<Vec<_>>();
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 201]);
    let ids = responses
        .iter()
        .map(|response| {
            serde_json::from_str::<Value>(&response.body).expect("response json")["id"].clone()
        })
        .collect::<Vec<_>>();
    assert_eq!(ids[0], ids[1]);
    assert_eq!(runtime.launch_count(), 1);
    let conn = store::open_store(&store_path(temp.path()))?;
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_concurrent_replay_observes_committed_created() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    store::initialize_store(&store_path(temp.path()))?;
    assert_adopted_launch_store_ready(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "created-window",
    );
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let runtime = std::sync::Arc::new(CommitWindowRuntime {
        launches: std::sync::atomic::AtomicUsize::new(0),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    let home = temp.path().to_path_buf();
    let first_body = body.clone();
    let first_runtime = std::sync::Arc::clone(&runtime);
    let first = spawn_commit_window_launch(home, first_body, first_runtime);

    match entered_rx.recv().context("observe first launch progress")? {
        CommitWindowEvent::Entered => {}
        CommitWindowEvent::Finished => {
            let response = first.join().expect("first adopted launch thread")?;
            anyhow::bail!(
                "first launch finished before runtime entry: status={} body={}",
                response.status,
                response.body
            );
        }
    }
    let replay_runtime = ConcurrentRecordingRuntime::default();
    let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["status"],
        "created"
    );
    assert_eq!(replay_runtime.launch_count(), 0);

    release_tx.send(())?;
    let first = first.join().expect("first adopted launch thread")?;
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(
        serde_json::from_str::<Value>(&first.body)?["status"],
        "running"
    );
    assert_eq!(runtime.launch_count(), 1);
    Ok(())
}

#[test]
fn adopted_launch_commit_window_announces_failure_before_runtime_entry() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (_release_tx, release_rx) = std::sync::mpsc::channel();
    let runtime = std::sync::Arc::new(CommitWindowRuntime {
        launches: std::sync::atomic::AtomicUsize::new(0),
        entered: entered_tx,
        release: Mutex::new(release_rx),
    });
    // Invalid input returns before the runtime seam. The same progress
    // protocol must report completion rather than wait forever for entry.
    let first = spawn_commit_window_launch(
        temp.path().to_path_buf(),
        json!({}),
        std::sync::Arc::clone(&runtime),
    );
    assert!(matches!(entered_rx.recv()?, CommitWindowEvent::Finished));
    let response = first.join().expect("first adopted launch thread")?;
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(runtime.launch_count(), 0);
    Ok(())
}

#[test]
fn adopted_launch_replay_and_conflict_precede_mutable_drift() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    let cwd = project_root.join("nested");
    std::fs::create_dir_all(&cwd)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let runtime = RecordingRuntime::default();
    let mut body =
        adopted_launch_body(&project_root, "sage", root_binding("sage"), "mutable-drift");
    body["cwd"] = json!(cwd);
    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);

    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let owner = maintenance.acquire_owner("test-maintenance", None)?;
    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    owner.release()?;
    std::fs::write(temp.path().join("familiars.toml"), "")?;
    let moved_project = temp.path().join("repo-moved");
    std::fs::rename(&project_root, &moved_project)?;

    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    let mut changed_targets = body.clone();
    changed_targets["projectRoot"] = json!(temp.path().join("missing-project"));
    changed_targets["cwd"] = json!("missing-cwd");
    changed_targets["harness"] = json!("no-such-harness-xyzzy");
    let replay = post_adopted_launch(temp.path(), &changed_targets, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);

    let mut conflict = changed_targets.clone();
    conflict["executionBinding"]["requestDigest"] = json!(digest('f'));
    conflict["requestAdoption"]["requestDigest"] = json!(digest('f'));
    let conflict = post_adopted_launch(temp.path(), &conflict, &runtime)?;
    assert_adoption_error(
        &conflict,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;

    for field in ["projectRoot", "cwd", "harness"] {
        let mut malformed = body.clone();
        malformed[field] = json!(42);
        let response = post_adopted_launch(temp.path(), &malformed, &runtime)?;
        assert_eq!(response.status, 400, "{field}: {}", response.body);
        let response_body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(response_body["error"]["code"], "invalid_request");
    }
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn adopted_launch_child_replay_precedes_parent_removal() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding =
        crate::execution_binding::parse(&root_binding("cody")).expect("fixture parent binding");
    insert_bound_session(temp.path(), "mutable-parent", "cody", Some(parent_binding))?;
    let binding = child_binding("sage", "mutable-parent", "graph-1", "node-1", "attempt-1");
    let mut body = adopted_launch_body(&project_root, "sage", binding, "parent-removal-replay");
    body["callerFamiliarId"] = json!("cody");
    let runtime = RecordingRuntime::default();
    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);

    let conn = store::open_store(&store_path(temp.path()))?;
    conn.execute("DELETE FROM sessions WHERE id = 'mutable-parent'", [])?;
    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn adopted_launch_maintenance_waiter_returns_committed_winner_without_sqlite_lock(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    store::initialize_store(&store_path(temp.path()))?;
    assert_adopted_launch_store_ready(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    maintenance.status()?;
    let maintenance_lock_path = project_root
        .join(".git")
        .join("coven-maintenance-gate")
        .join("lock");
    let maintenance_lock = crate::state_lock::open_lock_file(&maintenance_lock_path)?;
    fs2::FileExt::lock_exclusive(&maintenance_lock)?;

    let binding = root_binding("sage");
    let body = adopted_launch_body(&project_root, "sage", binding.clone(), "maintenance-winner");
    let adoption = body["requestAdoption"].clone();
    let home = temp.path().to_path_buf();
    let request_body = body.clone();
    let runtime = std::sync::Arc::new(ConcurrentRecordingRuntime::default());
    let request_runtime = std::sync::Arc::clone(&runtime);
    let request = std::thread::spawn(move || {
        post_adopted_launch(&home, &request_body, request_runtime.as_ref())
    });

    let lock_dir = temp.path().join("request-adoption-locks");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut gate_held = false;
    while std::time::Instant::now() < deadline && !gate_held {
        if let Ok(entries) = std::fs::read_dir(&lock_dir) {
            for entry in entries.flatten() {
                let probe = crate::state_lock::open_lock_file(&entry.path())?;
                match fs2::FileExt::try_lock_exclusive(&probe) {
                    Ok(()) => {
                        fs2::FileExt::unlock(&probe)?;
                    }
                    Err(error) if crate::state_lock::is_lock_contended(&error) => {
                        gate_held = true;
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
        if !gate_held {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    anyhow::ensure!(gate_held, "request must hold its adoption gate");

    persist_committed_adopted_session(
        temp.path(),
        "maintenance-winner-session",
        &project_root,
        "created",
        &current_timestamp(),
        &binding,
        &adoption,
    )?;

    let response = request.join().expect("maintenance waiter thread")?;
    fs2::FileExt::unlock(&maintenance_lock)?;
    assert_eq!(response.status, 200, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["id"], "maintenance-winner-session");
    assert_eq!(response_body["status"], "created");
    assert_eq!(runtime.launch_count(), 0);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_expired_committed_created_survives_reap_restart_and_replay() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["expiresAt"] = json!("2020-01-01T00:00:00Z");
    let adoption = request_adoption(
        "crash-before-runtime",
        binding["requestDigest"].as_str().expect("request digest"),
    );
    persist_committed_adopted_session(
        temp.path(),
        "committed-created",
        &project_root,
        "created",
        "2020-01-01T00:00:00Z",
        &binding,
        &adoption,
    )?;
    let conn = store::open_store(&store_path(temp.path()))?;
    assert_eq!(
        store::mark_stale_created_sessions_failed(
            &conn,
            "2026-01-01T00:00:00Z",
            &current_timestamp(),
        )?,
        0
    );
    drop(conn);

    let body = adopted_launch_body(&project_root, "sage", binding, "crash-before-runtime");
    let runtime = ConcurrentRecordingRuntime::default();
    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    let replay_body: Value = serde_json::from_str(&replay.body)?;
    assert_eq!(replay_body["id"], "committed-created");
    assert_eq!(replay_body["status"], "created");
    assert_eq!(runtime.launch_count(), 0);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_terminal_exit_wins_running_cas_and_replay_never_relaunches() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = TerminalAdoptedRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
    };
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "terminal-before-return",
    );

    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);
    let first_body: Value = serde_json::from_str(&first.body)?;
    assert_eq!(first_body["status"], "completed");
    assert_eq!(first_body["exit_code"], 0);
    let replay = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["status"],
        "completed"
    );
    assert_eq!(runtime.launch_count(), 1);
    Ok(())
}

#[test]
fn adopted_launch_publishes_running_once_before_blocked_runtime_and_remains_killable(
) -> anyhow::Result<()> {
    for (launch_mode, harness, key) in [
        ("stream", "claude", "blocked-stream-publication"),
        ("nonInteractive", "codex", "blocked-piped-publication"),
    ] {
        let temp = tempfile::tempdir()?;
        seed_familiars_toml(temp.path())?;
        let project_root = temp.path().join("repo");
        std::fs::create_dir_all(&project_root)?;
        let binding = root_binding("sage");
        let mut body = adopted_launch_body(&project_root, "sage", binding.clone(), key);
        body["launchMode"] = json!(launch_mode);
        body["harness"] = json!(harness);
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let runtime = std::sync::Arc::new(BlockingEstablishedRuntime {
            launches: std::sync::atomic::AtomicUsize::new(0),
            callbacks: std::sync::atomic::AtomicUsize::new(0),
            kills: std::sync::atomic::AtomicUsize::new(0),
            entered: Mutex::new(Some(entered_tx)),
            released: (Mutex::new(false), std::sync::Condvar::new()),
        });
        let request_home = temp.path().to_path_buf();
        let request_body = body.clone();
        let request_runtime = std::sync::Arc::clone(&runtime);
        let (response_tx, response_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = response_tx.send(post_adopted_launch(
                &request_home,
                &request_body,
                request_runtime.as_ref(),
            ));
        });

        // Hang guard: 10 s is far above any load-induced scheduling delay.
        let session_id = entered_rx.recv_timeout(std::time::Duration::from_secs(10))?;
        let conn = store::open_store(&store_path(temp.path()))?;
        assert_eq!(
            store::get_session(&conn, &session_id)?
                .context("blocked adopted session")?
                .status,
            "running",
            "{launch_mode} ownership was not published before delivery blocked"
        );
        assert_eq!(runtime.callback_count(), 1);
        assert!(matches!(
            response_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        let kill = handle_request_with_runtime(
            "POST",
            &format!("/sessions/{session_id}/kill"),
            temp.path(),
            None,
            Some(&json!({ "executionBinding": binding }).to_string()),
            runtime.as_ref(),
        )?;
        assert_eq!(kill.status, 202, "{launch_mode}: {}", kill.body);
        assert_eq!(runtime.kill_count(), 1);
        // Hang guard: 10 s is far above any load-induced scheduling delay.
        let response = response_rx.recv_timeout(std::time::Duration::from_secs(10))??;
        assert_eq!(response.status, 201, "{launch_mode}: {}", response.body);
        let launch_status = serde_json::from_str::<Value>(&response.body)?["status"]
            .as_str()
            .context("launch response status")?
            .to_string();
        assert!(
            launch_status == "running" || launch_status == "killed",
            "concurrent launch read returned {launch_status}"
        );
        assert_eq!(
            store::get_session(&conn, &session_id)?
                .context("killed blocked session")?
                .status,
            "killed"
        );
        assert_eq!(runtime.launch_count(), 1);
        assert_eq!(runtime.callback_count(), 1);

        let replay_runtime = ConcurrentRecordingRuntime::default();
        let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
        assert_eq!(replay.status, 200, "{launch_mode}: {}", replay.body);
        assert_eq!(
            serde_json::from_str::<Value>(&replay.body)?["status"],
            "killed"
        );
        assert_eq!(replay_runtime.launch_count(), 0);
    }
    Ok(())
}

#[test]
fn adopted_launch_retained_ownership_persists_running_and_replays_without_relaunch(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("private-retained-project");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["principalRef"] = json!("principal:private-retained");
    binding["familiarSnapshotDigest"] = json!(digest('f'));
    binding["projectDigest"] = json!(digest('d'));
    binding["graphId"] = json!("private-retained-graph");
    binding["nodeId"] = json!("private-retained-node");
    binding["attemptId"] = json!("private-retained-attempt");
    binding["requestDigest"] = json!(digest('e'));
    binding["policyRevision"] = json!("policy:private-retained");
    let key = "private-retained-adoption-key";
    let prompt = "private-retained-initial-input";
    let mut body = adopted_launch_body(&project_root, "sage", binding.clone(), key);
    body["prompt"] = json!(prompt);
    let runtime = RetainedOwnershipRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
        kills: std::sync::atomic::AtomicUsize::new(0),
        winning_status: None,
    };

    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(response.status, 500, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "launch_failed");
    assert_eq!(
        response_body["error"]["message"],
        "Session runtime launch failed after adoption."
    );
    assert_eq!(
        response_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );

    let conn = store::open_store(&store_path(temp.path()))?;
    let sessions = store::list_sessions(&conn)?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, "running");
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert_eq!(runtime.launch_count(), 1);
    let private_project = project_root.to_string_lossy().into_owned();
    let private_binding = binding.to_string();
    for private in [
        sessions[0].id.as_str(),
        key,
        binding["familiarSnapshotDigest"]
            .as_str()
            .expect("snapshot digest"),
        binding["projectDigest"].as_str().expect("project digest"),
        binding["requestDigest"].as_str().expect("request digest"),
        "principal:private-retained",
        "private-retained-graph",
        "private-retained-node",
        "private-retained-attempt",
        "policy:private-retained",
        private_binding.as_str(),
        prompt,
        private_project.as_str(),
    ] {
        assert!(
            !response.body.contains(private),
            "post-adoption response leaked private fixture data"
        );
    }

    let replay_runtime = ConcurrentRecordingRuntime::default();
    let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    let replay_body: Value = serde_json::from_str(&replay.body)?;
    assert_eq!(replay_body["id"], sessions[0].id);
    assert_eq!(replay_body["status"], "running");
    assert_eq!(replay_runtime.launch_count(), 0);
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    Ok(())
}

#[test]
fn adopted_launch_retained_ownership_does_not_overwrite_idle_or_terminal_winner(
) -> anyhow::Result<()> {
    for winning_status in ["idle", "completed"] {
        let temp = tempfile::tempdir()?;
        seed_familiars_toml(temp.path())?;
        let project_root = temp.path().join("repo");
        std::fs::create_dir_all(&project_root)?;
        let body = adopted_launch_body(
            &project_root,
            "sage",
            root_binding("sage"),
            &format!("retained-{winning_status}-winner"),
        );
        let runtime = RetainedOwnershipRuntime {
            coven_home: temp.path().to_path_buf(),
            launches: std::sync::atomic::AtomicUsize::new(0),
            kills: std::sync::atomic::AtomicUsize::new(0),
            winning_status: Some(winning_status),
        };

        let response = post_adopted_launch(temp.path(), &body, &runtime)?;
        assert_eq!(response.status, 500, "{winning_status}: {}", response.body);
        let conn = store::open_store(&store_path(temp.path()))?;
        let session = store::list_sessions(&conn)?
            .into_iter()
            .next()
            .context("retained winner session")?;
        assert_eq!(session.status, winning_status);
        assert_eq!(runtime.launch_count(), 1);

        let replay_runtime = ConcurrentRecordingRuntime::default();
        let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
        assert_eq!(replay.status, 200, "{winning_status}: {}", replay.body);
        assert_eq!(
            serde_json::from_str::<Value>(&replay.body)?["status"],
            winning_status
        );
        assert_eq!(replay_runtime.launch_count(), 0);
    }
    Ok(())
}

#[test]
fn adopted_launch_retained_running_session_remains_killable() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding = root_binding("sage");
    let body = adopted_launch_body(&project_root, "sage", binding.clone(), "retained-killable");
    let runtime = RetainedOwnershipRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
        kills: std::sync::atomic::AtomicUsize::new(0),
        winning_status: None,
    };

    let launch = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(launch.status, 500, "{}", launch.body);
    let conn = store::open_store(&store_path(temp.path()))?;
    let session = store::list_sessions(&conn)?
        .into_iter()
        .next()
        .context("retained running session")?;
    assert_eq!(session.status, "running");
    let kill_body = json!({ "executionBinding": binding }).to_string();

    let kill = handle_request_with_runtime(
        "POST",
        &format!("/sessions/{}/kill", session.id),
        temp.path(),
        None,
        Some(&kill_body),
        &runtime,
    )?;
    assert_eq!(kill.status, 202, "{}", kill.body);
    assert_eq!(runtime.kill_count(), 1);
    assert_eq!(
        store::get_session(&conn, &session.id)?
            .context("killed retained session")?
            .status,
        "killed"
    );
    Ok(())
}

#[test]
fn adopted_launch_runtime_failure_is_redacted_persisted_and_not_relaunched() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding = root_binding("sage");
    let key = "private-runtime-failure-key";
    let secret_digest = binding["requestDigest"]
        .as_str()
        .expect("request digest")
        .to_string();
    let body = adopted_launch_body(&project_root, "sage", binding.clone(), key);
    let runtime = FailingAdoptedRuntime {
        launches: std::sync::atomic::AtomicUsize::new(0),
        secret: format!("{key} {secret_digest} {}", binding),
        observed: Mutex::new(Vec::new()),
    };

    let failed = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(failed.status, 500, "{}", failed.body);
    let failed_body: Value = serde_json::from_str(&failed.body)?;
    assert_eq!(failed_body["error"]["code"], "launch_failed");
    assert_eq!(
        failed_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    for secret in [key, secret_digest.as_str()] {
        assert!(!failed.body.contains(secret), "leaked a sensitive value");
    }
    let conn = store::open_store(&store_path(temp.path()))?;
    let sessions = store::list_sessions(&conn)?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, "failed");
    let event_count: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
    assert_eq!(event_count, 0);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert_eq!(runtime.launch_count(), 1);
    assert!(runtime
        .observed
        .lock()
        .expect("observed launch")
        .iter()
        .all(|debug| !debug.contains(key) && !debug.contains(&secret_digest)));

    let replay_runtime = ConcurrentRecordingRuntime::default();
    let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["status"],
        "failed"
    );
    assert_eq!(replay_runtime.launch_count(), 0);
    Ok(())
}

#[test]
fn adopted_launch_running_persistence_failure_is_marked_and_never_relaunched() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "status-persistence-failure",
    );
    let runtime = StatusPersistenceFailRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
        callbacks: std::sync::atomic::AtomicUsize::new(0),
        fail_runtime: false,
        retain_runtime_ownership: false,
    };

    let failed = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(failed.status, 500, "{}", failed.body);
    let failed_body: Value = serde_json::from_str(&failed.body)?;
    assert_eq!(
        failed_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    assert_eq!(runtime.launch_count(), 1);
    assert_eq!(runtime.callback_count(), 1);
    assert_eq!(adoption_row_count(temp.path())?, 1);
    let conn = store::open_store(&store_path(temp.path()))?;
    let session = store::list_sessions(&conn)?
        .into_iter()
        .next()
        .context("created session remains")?;
    assert_eq!(session.status, "created");

    let replay = post_adopted_launch(temp.path(), &body, &ConcurrentRecordingRuntime::default())?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["status"],
        "created"
    );
    Ok(())
}

#[test]
fn adopted_launch_failed_status_persistence_still_returns_exact_marker() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "failed-status-persistence",
    );
    let runtime = StatusPersistenceFailRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
        callbacks: std::sync::atomic::AtomicUsize::new(0),
        fail_runtime: true,
        retain_runtime_ownership: false,
    };

    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(response.status, 500, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "launch_failed");
    assert_eq!(
        response_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    let conn = store::open_store(&store_path(temp.path()))?;
    let sessions = store::list_sessions(&conn)?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, "created");
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert_eq!(runtime.launch_count(), 1);
    assert_eq!(runtime.callback_count(), 0);
    Ok(())
}

#[test]
fn adopted_launch_retained_status_persistence_failure_is_marked_and_never_relaunched(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = adopted_launch_body(
        &project_root,
        "sage",
        root_binding("sage"),
        "retained-status-persistence",
    );
    let runtime = StatusPersistenceFailRuntime {
        coven_home: temp.path().to_path_buf(),
        launches: std::sync::atomic::AtomicUsize::new(0),
        callbacks: std::sync::atomic::AtomicUsize::new(0),
        fail_runtime: false,
        retain_runtime_ownership: true,
    };

    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(response.status, 500, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "launch_failed");
    assert_eq!(
        response_body["error"]["message"],
        "Session runtime status could not be persisted after adoption."
    );
    assert_eq!(
        response_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    let conn = store::open_store(&store_path(temp.path()))?;
    let sessions = store::list_sessions(&conn)?;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].status, "created");
    assert_eq!(adoption_row_count(temp.path())?, 1);
    assert_eq!(runtime.launch_count(), 1);
    assert_eq!(runtime.callback_count(), 1);

    let replay_runtime = ConcurrentRecordingRuntime::default();
    let replay = post_adopted_launch(temp.path(), &body, &replay_runtime)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        serde_json::from_str::<Value>(&replay.body)?["status"],
        "created"
    );
    assert_eq!(replay_runtime.launch_count(), 0);
    Ok(())
}

#[test]
fn adopted_launch_conflict_matrix_and_new_attempt() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = adopted_launch_body(&project_root, "sage", root_binding("sage"), "conflict-key");
    let first = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_eq!(first.status, 201, "{}", first.body);
    let retained_id = serde_json::from_str::<Value>(&first.body)?["id"]
        .as_str()
        .unwrap()
        .to_string();

    let mut changed_digest = body.clone();
    changed_digest["executionBinding"]["requestDigest"] = json!(digest('f'));
    changed_digest["requestAdoption"]["requestDigest"] = json!(digest('f'));
    let response = post_adopted_launch(temp.path(), &changed_digest, &runtime)?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;

    let mut changed_binding = body.clone();
    changed_binding["executionBinding"]["attemptId"] = json!("different-attempt");
    let response = post_adopted_launch(temp.path(), &changed_binding, &runtime)?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;

    let mut changed_key = body.clone();
    changed_key["requestAdoption"]["key"] = json!("different-key-same-scope");
    let response = post_adopted_launch(temp.path(), &changed_key, &runtime)?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "executionBinding.attemptId",
    )?;
    for secret in [
        "conflict-key",
        "different-key-same-scope",
        retained_id.as_str(),
        digest('c').as_str(),
    ] {
        assert!(!response.body.contains(secret), "leaked a sensitive value");
    }

    let mut new_attempt = body.clone();
    new_attempt["executionBinding"]["attemptId"] = json!("attempt-2");
    new_attempt["requestAdoption"]["key"] = json!("new-attempt-key");
    let response = post_adopted_launch(temp.path(), &new_attempt, &runtime)?;
    assert_eq!(response.status, 201, "{}", response.body);
    assert_eq!(runtime.launches.borrow().len(), 2);
    assert_eq!(adoption_row_count(temp.path())?, 2);
    Ok(())
}

#[test]
fn adopted_launch_global_key_conflicts_with_input_operation() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value).expect("fixture binding parses");
    insert_bound_session(temp.path(), "input-session", "sage", Some(binding.clone()))?;
    let adoption = crate::request_adoption::parse(&request_adoption(
        "cross-operation-key",
        &binding.request_digest,
    ))
    .expect("input adoption parses");
    let conn = store::open_store(&store_path(temp.path()))?;
    store::insert_input_adoption(
        &conn,
        "input-adoption",
        "input-session",
        &adoption,
        &binding,
        &current_timestamp(),
    )?;
    let body = adopted_launch_body(&project_root, "sage", binding_value, "cross-operation-key");

    let response = post_adopted_launch(temp.path(), &body, &ConcurrentRecordingRuntime::default())?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;
    Ok(())
}

#[test]
fn adopted_launch_validates_adoption_relationship_before_mutable_admission() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let missing_project = temp.path().join("missing-project");
    let runtime = RecordingRuntime::default();
    let mut body = adopted_launch_body(
        &missing_project,
        "missing-familiar",
        root_binding("missing-familiar"),
        "bad key with spaces",
    );
    body["harness"] = json!("missing-harness");
    body["executionBinding"]["expiresAt"] = json!("2020-01-01T00:00:00Z");
    let response = post_adopted_launch(temp.path(), &body, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption.key",
    )?;
    assert!(runtime.launches.borrow().is_empty());
    let conn = store::open_store(&store_path(temp.path()))?;
    assert!(store::list_sessions(&conn)?.is_empty());
    assert_eq!(adoption_row_count(temp.path())?, 0);

    let mut mismatched = adopted_launch_body(
        &missing_project,
        "sage",
        root_binding("sage"),
        "digest-mismatch",
    );
    mismatched["requestAdoption"]["requestDigest"] = json!(digest('f'));
    let response = post_adopted_launch(temp.path(), &mismatched, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption.requestDigest",
    )?;

    let mut unsupported = adopted_launch_body(
        &missing_project,
        "sage",
        root_binding("sage"),
        "unsupported-contract",
    );
    unsupported["requestAdoption"]["contract"] = json!("psyche.request_adoption.v2");
    let response = post_adopted_launch(temp.path(), &unsupported, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_unsupported",
        "requestAdoption.contract",
    )?;

    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(git.success());
    let maintenance = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let owner = maintenance.acquire_owner("precedence-owner", None)?;
    let child = child_binding("sage", "missing-parent", "graph-1", "node-1", "attempt-1");
    let mut invalid_child = adopted_launch_body(&project_root, "sage", child, "invalid child key");
    invalid_child["callerFamiliarId"] = json!("cody");
    let response = post_adopted_launch(temp.path(), &invalid_child, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption.key",
    )?;
    owner.release()?;
    Ok(())
}

#[test]
fn adopted_launch_route_requires_request_adoption_and_execution_binding() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();

    let missing_adoption = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "bound legacy shape",
        "familiarId": "sage",
        "executionBinding": root_binding("sage"),
    });
    let response = post_adopted_launch(temp.path(), &missing_adoption, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_required",
        "requestAdoption",
    )?;

    let unbound_with_adoption = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "unbound",
        "requestAdoption": request_adoption("unbound-key", &digest('c')),
    });
    let response = post_adopted_launch(temp.path(), &unbound_with_adoption, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "executionBinding",
    )?;
    assert!(runtime.launches.borrow().is_empty());
    Ok(())
}

#[test]
fn bound_legacy_launch_requires_adoption_and_never_executes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project_root = temp.path().join("missing-project");
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "no-such-harness",
        "prompt": "legacy bound launch",
        "familiarId": "sage",
        "executionBinding": root_binding("sage"),
    });
    let response = handle_request_with_runtime(
        "POST",
        "/api/v1/sessions",
        temp.path(),
        None,
        Some(&body.to_string()),
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_required",
        "requestAdoption",
    )?;
    assert!(runtime.launches.borrow().is_empty());
    assert!(!store_path(temp.path()).exists());
    Ok(())
}

#[test]
fn adopted_launch_rejects_adoption_on_legacy_unbound_and_external_routes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let adoption = request_adoption("wrong-route", &digest('c'));
    let runtime = RecordingRuntime::default();
    let unbound = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "unbound",
        "requestAdoption": adoption,
    });
    let response = handle_request_with_runtime(
        "POST",
        "/api/v1/sessions",
        temp.path(),
        None,
        Some(&unbound.to_string()),
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "executionBinding",
    )?;

    let external = json!({
        "id": "external-1",
        "projectRoot": project_root,
        "harness": "codex",
        "requestAdoption": request_adoption("external-key", &digest('c')),
    });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&external.to_string()),
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption",
    )?;
    assert!(runtime.launches.borrow().is_empty());
    Ok(())
}

#[test]
fn bound_launch_does_not_leak_the_unknown_familiar_id() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "no-such-familiar",
        "executionBinding": root_binding("no-such-familiar"),
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_eq!(response.status, 400, "{}", response.body);
    assert!(
        response.body.contains("unknown_familiar"),
        "expected unknown familiar error, got: {}",
        response.body
    );
    assert!(
        !response.body.contains("no-such-familiar"),
        "a bound launch must not echo the submitted familiar id back, got: {}",
        response.body
    );
    let payload: Value = serde_json::from_str(&response.body)?;
    assert_eq!(payload["error"]["details"]["fields"], json!(["familiarId"]));
    assert!(
        runtime.launches.borrow().is_empty(),
        "unknown familiar must not launch a runtime"
    );
    Ok(())
}

#[test]
fn unbound_launch_keeps_the_legacy_unknown_familiar_details() -> anyhow::Result<()> {
    // The redaction is scoped to bound launches; the legacy unbound shape
    // is relied on by existing clients and must not change with it.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "hi",
        "familiarId": "no-such-familiar",
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 400, "{}", response.body);
    let payload: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        payload["error"]["details"]["familiarId"], "no-such-familiar",
        "unbound launches keep echoing the submitted id: {}",
        response.body
    );
    Ok(())
}

#[test]
fn bound_root_launch_persists_the_exact_binding() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime {
        registration: Some(Default::default()),
        ..Default::default()
    };
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "executionBinding": root_binding("sage"),
    })
    .to_string();

    // Bound admission must work even while the independent writer is busy.
    let response = runtime
        .registration_writer()
        .unwrap()
        .with_connection(&store_path(temp_dir.path()), |_| {
            post_adopted_bound_body(temp_dir.path(), &body, &runtime)
        })?;

    assert_eq!(response.status, 201, "{}", response.body);
    let response: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response["familiar_id"], "sage");
    assert_eq!(response["execution_binding"], root_binding("sage"));
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn bound_child_launch_correlates_and_persists() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime {
        registration: Some(Default::default()),
        ..Default::default()
    };
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    // Bound admission must work even while the independent writer is busy.
    let response = runtime
        .registration_writer()
        .unwrap()
        .with_connection(&store_path(temp_dir.path()), |_| {
            post_adopted_bound_body(temp_dir.path(), &body, &runtime)
        })?;

    assert_eq!(response.status, 201, "{}", response.body);
    let response: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response["familiar_id"], "sage");
    assert_eq!(response["execution_binding"], binding);
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn bound_launch_missing_familiar_id_is_rejected() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "executionBinding": root_binding("sage"),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(&response, 400, "execution_binding_invalid", &["familiarId"])?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_canonical_familiar_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "executionBinding": root_binding("cody"),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["executionBinding.familiarId"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_whitespace_padded_top_level_familiar_id() -> anyhow::Result<()> {
    // Regression (issue #728 Task 6, finding 5): trimming " sage " to
    // "sage" would resolve to, and byte-match, the canonical familiar id
    // — but a bound launch must reject the raw padded value outright
    // rather than silently normalizing it into a match, per the
    // no-normalization rule (§3.1). This must fail before familiar
    // resolution, the runtime, or the store are touched.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": " sage ",
        "executionBinding": root_binding("sage"),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(&response, 400, "execution_binding_invalid", &["familiarId"])?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn unbound_launch_still_trims_top_level_familiar_id() -> anyhow::Result<()> {
    // Positive control paired with the regression above: legacy unbound
    // launches must keep their existing trim/collapse behavior — this
    // rule only applies to a bound launch.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": " sage ",
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 201, "{}", response.body);
    let response: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response["familiar_id"], "sage");
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn child_binding_missing_parent_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let mut binding = root_binding("sage");
    binding["delegationDigest"] = json!(digest('e'));
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.parent"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn child_binding_missing_delegation_digest_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let mut binding = binding;
    binding["delegationDigest"] = Value::Null;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.delegationDigest"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn child_binding_missing_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["callerFamiliarId"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn child_binding_with_whitespace_padded_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    // Regression: trimming " cody" to "cody" would byte-match the
    // parent's canonical familiar id, but the raw value carries padding
    // and must be rejected as invalid rather than silently normalized
    // into a match.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": " cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["callerFamiliarId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_binding_with_exact_caller_familiar_id_matches_byte_for_byte() -> anyhow::Result<()> {
    // Positive control paired with the padding regression above: the
    // exact, unpadded value must still be accepted and correlated.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_eq!(response.status, 201, "{}", response.body);
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

/// Regressions (#728 Task 3, §2.4): parent familiar correlation must
/// compare the request's `callerFamiliarId` against the referenced
/// parent's own `SessionRecord.familiar_id` — never against the parent
/// binding's internal `executionBinding.familiarId`. The parent here is
/// deliberately constructed with those two values set differently
/// ("mirror-familiar" as the session record's familiar, "cody" baked
/// into its stored binding) so a comparison against the wrong field
/// cannot coincidentally pass.
#[test]
fn child_launch_correlates_against_parent_session_familiar_id_not_binding_familiar_id(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(
        temp_dir.path(),
        "parent-1",
        "mirror-familiar",
        Some(parent_binding),
    )?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "mirror-familiar",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_eq!(response.status, 201, "{}", response.body);
    assert_eq!(runtime.launches.borrow().len(), 1);
    Ok(())
}

#[test]
fn child_launch_rejects_caller_familiar_id_matching_only_parent_binding_familiar_id(
) -> anyhow::Result<()> {
    // The inverse of the regression above: "cody" matches the parent's
    // stored *binding* familiarId, but not the parent *session record's*
    // familiar_id ("mirror-familiar"). Correlation must still fail —
    // proving the fix reads the session record field and doesn't just
    // relax the check entirely.
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(
        temp_dir.path(),
        "parent-1",
        "mirror-familiar",
        Some(parent_binding),
    )?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["callerFamiliarId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_launch_with_missing_parent_session_returns_404() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "missing-parent", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_eq!(response.status, 404, "{}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "session_not_found");
    // A missing referenced parent must report only the normative field
    // path — never echo the (nonexistent) parent session id back to the
    // caller.
    assert_eq!(
        body["error"]["details"],
        json!({ "fields": ["parent.sessionId"] }),
        "{}",
        response.body
    );
    assert!(
        !response.body.contains("missing-parent"),
        "404 details must never echo the referenced parent session id, got: {}",
        response.body
    );
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn child_launch_with_unbound_parent_returns_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    insert_test_session(temp_dir.path(), "parent-1")?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["parent.sessionId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_launch_rejects_parent_familiar_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "sage",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["callerFamiliarId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_launch_rejects_parent_graph_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-wrong", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["parent.graphId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_launch_rejects_parent_node_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-wrong", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["parent.nodeId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

#[test]
fn child_launch_rejects_parent_attempt_mismatch() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-wrong");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_mismatch",
        &["parent.attemptId"],
    )?;
    assert_no_new_row_and_no_launch(temp_dir.path(), &runtime, 1)?;
    Ok(())
}

// -- Atomic parent correlation across concurrent writers (issue #728 --
// -- BLOCKER 1, final review) ------------------------------------------

/// Store/helper-level proof that the `correlate_child_parent` +
/// child-insert sequence `launch_session` runs after the maintenance
/// gate is a genuinely atomic unit against a concurrent writer, not just
/// "the same connection performing two separate autocommit statements".
///
/// Deterministic and sleep-free: a second, independent connection to the
/// same store file is configured with a zero busy timeout, so an attempt
/// to write while our `IMMEDIATE` transaction still holds the write lock
/// fails immediately with `SQLITE_BUSY` — proving the lock, not timing,
/// is what a concurrent sacrifice/delete would actually run into for the
/// whole span between revalidation and the child row's insert.
#[test]
fn child_parent_transaction_blocks_concurrent_parent_write_until_commit() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let path = store_path(temp_dir.path());
    let mut conn = crate::store::open_store(&path)?;
    let parent = crate::execution_binding::ExecutionBindingParent {
        session_id: "parent-1".to_string(),
        graph_id: "graph-1".to_string(),
        node_id: "node-1".to_string(),
        attempt_id: "attempt-1".to_string(),
    };

    // Mirrors `launch_session`'s post-gate step exactly: an `IMMEDIATE`
    // transaction on the connection that will also perform the insert.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    assert_eq!(
        correlate_child_parent(&tx, &parent, Some("cody"))?,
        Ok(()),
        "parent is still valid at this point and must revalidate cleanly"
    );

    // A concurrent writer — standing in for a `sacrifice`/delete request
    // handled on another connection — must not be able to touch
    // `parent-1` while our transaction still holds the write lock.
    let concurrent_writer = rusqlite::Connection::open(&path)?;
    concurrent_writer.execute_batch("PRAGMA busy_timeout = 0;")?;
    let concurrent_delete =
        concurrent_writer.execute("DELETE FROM sessions WHERE id = 'parent-1'", []);
    match concurrent_delete {
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::DatabaseBusy => {}
        other => panic!(
            "a concurrent delete must be blocked (SQLITE_BUSY) while the child-insert \
             transaction holds the write lock, got: {other:?}"
        ),
    }

    // Insert the child row inside the same transaction, exactly as
    // `launch_session` does, then commit — releasing the write lock.
    let child = test_child_session_record("child-1", "sage", &parent);
    crate::store::insert_session(&tx, &child)?;
    tx.commit()?;

    // Only now can the concurrent writer proceed. The parent survived
    // (our commit won the race) and the child is present too.
    concurrent_writer
        .execute("DELETE FROM sessions WHERE id = 'does-not-exist'", [])
        .expect("write lock must be free once our transaction has committed");
    let verify_conn = crate::store::open_store(&path)?;
    assert!(store::get_session(&verify_conn, "parent-1")?.is_some());
    assert!(store::get_session(&verify_conn, "child-1")?.is_some());
    Ok(())
}

/// Route-level regression: a concurrent parent sacrifice/delete landing
/// exactly between the advisory pre-gate correlation and the final,
/// in-transaction revalidation must never let the child through. Uses
/// the `parent_correlation_advisory_check_completed_failpoint` seam
/// (compiled out of every non-test build) to run a real delete, through
/// a genuinely separate connection, at precisely that window — no sleep,
/// no timing guess, and no reliance on the API test harness being able
/// to interleave two real OS threads against a single synchronous
/// request.
#[test]
fn child_launch_final_revalidation_catches_parent_sacrificed_after_initial_validation(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime {
        registration: Some(Default::default()),
        ..Default::default()
    };
    let binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let path = store_path(temp_dir.path());
    let _failpoint = ParentCorrelationFailpointGuard::install(move || {
        // A real concurrent writer, on its own connection, sacrificing
        // the parent that the advisory check just validated — the exact
        // race BLOCKER 1 closes.
        let conn = crate::store::open_store(&path).expect("open concurrent connection");
        conn.execute("DELETE FROM sessions WHERE id = 'parent-1'", [])
            .expect("concurrent parent delete");
    });

    // Bound admission must work even while the independent writer is busy.
    let response = runtime
        .registration_writer()
        .unwrap()
        .with_connection(&store_path(temp_dir.path()), |_| {
            post_adopted_bound_body(temp_dir.path(), &body, &runtime)
        })?;

    // Caught by the in-transaction revalidation, which reports the
    // parent exactly like a launch against an always-missing parent
    // would (issue #728, §2.4) — same code, same field path.
    assert_eq!(response.status, 404, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "session_not_found");
    assert_eq!(
        response_body["error"]["details"],
        json!({ "fields": ["parent.sessionId"] })
    );
    // The parent row was removed by the failpoint itself, and no child
    // row was ever admitted: the store ends up with zero rows.
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    assert_eq!(adoption_row_count(temp_dir.path())?, 0);
    Ok(())
}

#[test]
fn bound_launch_rejects_unknown_contract() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["contract"] = json!("psyche.execution_binding.v2");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_unsupported",
        &["executionBinding.contract"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_unknown_top_level_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["extra"] = json!(true);

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_unknown_parent_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    binding["parent"]["extra"] = json!(true);

    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.parent"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_invalid_opaque_field() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["policyRevision"] = json!("bad revision with spaces");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.policyRevision"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_too_long_opaque_field() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["graphId"] = json!("g".repeat(256));

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.graphId"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_malformed_digest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["projectDigest"] = json!("sha256:not-a-real-digest");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.projectDigest"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_malformed_timestamp() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["expiresAt"] = json!("2099-01-01T00:00:00.000Z");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.expiresAt"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_rejects_elapsed_expiry() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["expiresAt"] = json!("2000-01-01T00:00:00Z");

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_expired",
        &["executionBinding.expiresAt"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn bound_launch_binding_errors_precede_maintenance_lock() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(init.success());
    let gate = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let owner = gate.acquire_owner("cave-delete", None)?;

    // An invalid binding (missing familiarId at the top level) must be
    // reported before the maintenance gate is ever consulted.
    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "", root_binding("sage"))?;
    // familiarId "" normalizes to None (session_launch::resolve_familiar),
    // so this is the "bound launch requires familiarId" case.
    assert_binding_error(&response, 400, "execution_binding_invalid", &["familiarId"])?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    owner.release()?;
    Ok(())
}

#[test]
fn bound_launch_exact_replay_reuses_one_session() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let binding = root_binding("sage");

    let (first, first_runtime) =
        run_bound_launch(&temp_dir, &project_root, "sage", binding.clone())?;
    assert_eq!(first.status, 201, "{}", first.body);
    assert_eq!(first_runtime.launches.borrow().len(), 1);
    let (replay, replay_runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(replay_runtime.launches.borrow().len(), 0);
    assert_eq!(
        serde_json::from_str::<Value>(&first.body)?["id"],
        serde_json::from_str::<Value>(&replay.body)?["id"]
    );

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert_eq!(store::list_sessions(&conn)?.len(), 1);
    assert_eq!(adoption_row_count(temp_dir.path())?, 1);
    Ok(())
}

#[test]
fn bound_launch_errors_redact_supplied_values() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "parent-1", "cody", Some(parent_binding))?;

    let runtime = RecordingRuntime::default();
    let binding = child_binding(
        "sage",
        "parent-1",
        "graph-should-not-leak",
        "node-1",
        "attempt-1",
    );
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": binding,
    })
    .to_string();

    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;

    assert_eq!(response.status, 409, "{}", response.body);
    assert!(
        !response.body.contains("graph-should-not-leak"),
        "error body must not leak the supplied graphId, got: {}",
        response.body
    );
    assert!(
        !response.body.contains(&digest('a')),
        "error body must not leak a supplied digest, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn input_and_kill_reject_orphaned_sessions_as_not_live() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session_with_status(temp_dir.path(), "session-1", "orphaned")?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
    )?;
    let kill = handle_request("POST", "/sessions/session-1/kill", temp_dir.path(), None)?;

    assert_eq!(input.status, 409);
    assert_eq!(kill.status, 409);
    assert!(input.body.contains(r#""code":"session_not_live""#));
    assert!(kill.body.contains(r#""code":"session_not_live""#));
    Ok(())
}

#[test]
fn handoff_claim_acknowledgement_import_fences_source_and_is_idempotent() -> anyhow::Result<()> {
    let (temp, workspace) = portable_handoff_fixture()?;
    let offered = handle_request_with_body(
        "POST",
        "/api/v1/sessions/session-1/handoffs",
        temp.path(),
        None,
        Some(&handoff_packet().to_string()),
    )?;
    assert_eq!(offered.status, 201);
    let offered: Value = serde_json::from_str(&offered.body)?;
    assert_eq!(
        offered["packet"]["currentState"]["loadedContextSummary"],
        "[REDACTED]"
    );
    let handoff_id = offered["handoff"]["id"].as_str().unwrap();
    let generation = offered["handoff"]["generation"].as_i64().unwrap();
    let claim = json!({
        "expectedGeneration": generation,
        "claimant": "device:phone-1",
        "idempotencyKey": "claim-1",
        "destinationWorkspace": workspace,
    });
    let stale = handle_request_with_body(
        "POST", &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/claim"),
        temp.path(), None,
        Some(&json!({ "expectedGeneration": generation - 1, "claimant": "device:phone-1", "idempotencyKey": "stale", "destinationWorkspace": offered["workspace"] }).to_string()),
    )?;
    assert_eq!(stale.status, 409);
    let claimed = handle_request_with_body(
        "POST",
        &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/claim"),
        temp.path(),
        None,
        Some(&claim.to_string()),
    )?;
    assert_eq!(claimed.status, 200);
    let retry = handle_request_with_body(
        "POST",
        &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/claim"),
        temp.path(),
        None,
        Some(&claim.to_string()),
    )?;
    assert_eq!(retry.status, 200);
    let recovered = handle_request(
        "GET",
        "/api/v1/sessions/session-1/handoffs?latest=true",
        temp.path(),
        None,
    )?;
    assert_eq!(
        serde_json::from_str::<Value>(&recovered.body)?["handoffs"][0]["state"],
        "claimed"
    );
    let input = handle_request_with_body(
        "POST",
        "/api/v1/sessions/session-1/input",
        temp.path(),
        None,
        Some(r#"{"data":"late"}"#),
    )?;
    assert_eq!(input.status, 409);
    let acknowledgement = handle_request_with_body(
        "POST",
        &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/ack"),
        temp.path(),
        None,
        Some(r#"{"claimant":"device:phone-1"}"#),
    )?;
    assert_eq!(acknowledgement.status, 200);
    let imported = handle_request_with_body(
        "POST",
        &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/continuations"),
        temp.path(),
        None,
        Some(r#"{"destination":"device:phone-1"}"#),
    )?;
    assert_eq!(imported.status, 201);
    let imported: Value = serde_json::from_str(&imported.body)?;
    assert_eq!(imported["provenance"]["sourceSessionId"], "session-1");
    assert_eq!(imported["provenance"]["generation"], generation);
    assert!(imported["prompt"]
        .as_str()
        .unwrap()
        .contains("untrusted context"));
    let retry_import = handle_request_with_body(
        "POST",
        &format!("/api/v1/sessions/session-1/handoffs/{handoff_id}/continuations"),
        temp.path(),
        None,
        Some(r#"{"destination":"device:phone-1"}"#),
    )?;
    let retry_import: Value = serde_json::from_str(&retry_import.body)?;
    assert_eq!(
        retry_import["continuation"]["id"],
        imported["continuation"]["id"]
    );
    Ok(())
}

#[test]
#[cfg(unix)]
fn identity_predicate_recovery_handles_unavailable_materialization_without_panicking() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (_, proposal_id, workspace) = stage_pending_identity_predicate_edit(home)?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ApplyBeforeAudit,
        proposal_id.clone(),
    )));
    assert!(decide_threads_proposal(home, &proposal_id, "approve", Some("{}")).is_err());
    let claim = find_pending_decision_claim(home, &proposal_id, "approve")
        .context("interrupted approval leaves a claim")?;
    let before = std::fs::read(&claim)?;
    let document = read_pending_proposal_document(&claim)?;
    let outside = home.join("outside-note.md");
    std::fs::write(&outside, "outside\n")?;
    std::fs::remove_file(workspace.join("reviewed/note.md"))?;
    std::os::unix::fs::symlink(&outside, workspace.join("reviewed/note.md"))?;
    let config = ward::WardConfig::load(&workspace)?.context("fixture Ward exists")?;
    // Exercise the fallible helper without poisoning the process-wide lock
    // if this regression ever reintroduces a panic.
    let commitment = proposal_recovery_commitment(
        &config,
        &document,
        ProposalRecoveryContext {
            coven_home: home,
            workspace: &workspace,
            familiar_id: "sage",
            authorization: &authorization_from_writer(&document.pending().writer),
            baseline_snapshot: &BTreeMap::new(),
            identity_context: None,
            require_bound_identity_context: false,
            version: ProposalRecoveryVersion::V3,
        },
    );
    assert!(commitment.is_err());
    assert!(decide_threads_proposal(home, &proposal_id, "approve", Some("{}")).is_err());
    assert_eq!(std::fs::read(claim)?, before);
    assert_eq!(std::fs::read_to_string(outside)?, "outside\n");
    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes.md","contents":"still usable\n"}]}"#,
    )?;
    assert_eq!(response.status, 200, "got {}", response.body);
    Ok(())
}

#[test]
fn identity_predicate_recovery_preserves_claim_if_identity_evidence_diverged() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (_pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    std::fs::write(workspace.join("SOUL.md"), valid_identity_soul())?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ApplyBeforeAudit,
        proposal_id.clone(),
    )));

    let interrupted = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    );
    assert!(interrupted.is_err());

    let claim = find_pending_decision_claim(home, &proposal_id, "approve")
        .expect("interrupted approval leaves a recovery claim");
    std::fs::write(
        workspace.join("IDENTITY.md"),
        "# IDENTITY.md - Synthetic-identity\n- **Name:** Synthetic-identity\n- **Pronouns:** she/her\n",
    )?;

    let retry = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(retry.status, 409, "got {}", retry.body);
    let body: Value = serde_json::from_str(&retry.body)?;
    assert_eq!(body["why"], "proposal-recovery-evidence-diverged");
    assert!(claim.exists(), "recovery claim must remain durable");
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        valid_identity_soul()
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools after\n"
    );
    Ok(())
}

#[test]
fn identity_predicate_recovery_restores_pending_after_proven_drift_rollback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ApplyBeforeAudit,
        proposal_id.clone(),
    )));
    let interrupted = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    );
    assert!(interrupted.is_err());

    let claim = find_pending_decision_claim(home, &proposal_id, "approve")
        .expect("interrupted approval leaves a recovery claim");
    std::fs::write(workspace.join("TOOLS.md"), "Synthetic tools before\n")?;
    crate::ward::set_conditional_write_actions(
        workspace.canonicalize()?.join("TOOLS.md"),
        vec![(
            workspace.canonicalize()?.join("IDENTITY.md"),
            b"# IDENTITY.md - Synthetic-other\n- **Name:** Synthetic-other\n- **Pronouns:** they/them\n"
                .to_vec(),
        )],
    );

    let retry = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(retry.status, 409, "got {}", retry.body);
    let body: Value = serde_json::from_str(&retry.body)?;
    assert_eq!(body["why"], "proposal-revalidation-failed");
    assert_eq!(body["terminal"], false);
    assert!(
        pending.exists(),
        "proven rollback must restore the proposal"
    );
    assert!(!claim.exists(), "applying claim must not remain stranded");
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools before\n"
    );
    Ok(())
}

#[test]
fn idempotent_terminal_cleanup_releases_orphaned_pending_capacity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
    )?;
    let authority: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    let template = serde_json::to_vec(&authority)?;
    let revision = proposal_revision(&authority)?;
    let approved = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&json!({ "expectedRevision": revision }).to_string()),
    )?;
    assert_eq!(approved.status, 200, "got {}", approved.body);

    let orphan = home
        .join("pending")
        .join(format!("orphan-{proposal_id}.json"));
    std::fs::write(&orphan, &template)?;
    write_pending_quota_fillers(home, &template, 63, "zzzz-idempotent")?;
    let full = post_edits(
        home,
        r#"{"edits":[{"target":"reviewed/skill.md","contents":"blocked"}]}"#,
    )?;
    assert_eq!(full.status, 413, "got {}", full.body);

    let cleanup = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        None,
    )?;
    assert_eq!(cleanup.status, 200, "got {}", cleanup.body);
    let cleanup: Value = serde_json::from_str(&cleanup.body)?;
    assert_eq!(cleanup["idempotent"], true);
    assert!(!orphan.exists());

    let admitted = post_edits(
        home,
        r#"{"edits":[{"target":"reviewed/skill.md","contents":"next"}]}"#,
    )?;
    assert_eq!(
        admitted.status, 202,
        "terminal cleanup capacity was not reusable: {}",
        admitted.body
    );
    Ok(())
}

#[test]
fn conflicting_recovery_request_cannot_release_reserved_audit_capacity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (_pending, proposal_id) = stage_pending_protected_edit(home)?;
    let workspace = home.join("familiars").join("sage");
    std::fs::write(workspace.join("SOUL.md"), "# Sage\n")?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ApplyBeforeAudit,
        proposal_id.clone(),
    )));
    let interrupted = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some("{}"),
    );
    assert!(interrupted.is_err());
    let token = format!("proposal:{proposal_id}:approve");

    let conflict = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some("{}"),
    )?;

    assert_eq!(conflict.status, 409, "got {}", conflict.body);
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let reserved: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM coven_ward_audit_reservations
         WHERE token = ?1",
        [&token],
        |row| row.get(0),
    )?;
    assert_eq!(
        reserved, 1,
        "an unrelated conflicting retry must not release recovery capacity"
    );
    Ok(())
}

#[test]
fn opposite_retry_preserves_the_original_durable_decision() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
    )?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ClaimBeforeValidation,
        proposal_id.clone(),
    )));
    assert!(handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )
    .is_err());

    let conflict = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&decision_body),
    )?;
    assert_eq!(conflict.status, 409);
    assert!(conflict.body.contains("proposal-decision-conflict"));
    assert!(pending.exists());
    assert!(!home.join("pending/quarantine").exists());
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let (approval, rejection): (i64, i64) = conn.query_row(
        "SELECT
             COUNT(*) FILTER (WHERE token = ?1),
             COUNT(*) FILTER (WHERE token = ?2)
         FROM coven_ward_audit_reservations",
        rusqlite::params![
            format!("proposal:{proposal_id}:approve"),
            format!("proposal:{proposal_id}:reject"),
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((approval, rejection), (1, 0));
    drop(conn);

    assert_eq!(process_due_threads_proposals(home)?, 1);
    Ok(())
}

// -- Bound session mutations: exact proof + metadata isolation (issue
// #728 Task 4) ---------------------------------------------------------

#[test]
fn adopted_input_strips_proof_and_adoption_from_runtime_and_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-input", "sage", Some(stored))?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "data": "hello",
        "executionBinding": root_binding("sage"),
        "requestAdoption": request_adoption("bound-input-key", &digest('d')),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/bound-input/adopted-input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.input_payloads.borrow().as_slice(),
        &[json!({ "data": "hello" })],
        "executionBinding must never reach SessionRuntime::send_input"
    );
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    let events = crate::store::list_events(&conn, "bound-input")?;
    let input_event = events
        .iter()
        .find(|event| event.kind == "input")
        .expect("input event should be persisted");
    let payload: Value = serde_json::from_str(&input_event.payload_json)?;
    assert_eq!(
        payload,
        json!({ "data": "hello" }),
        "executionBinding must never reach the persisted input event"
    );
    Ok(())
}

#[test]
fn bound_kill_consumes_proof_without_event_leak() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-kill", "sage", Some(stored))?;
    let runtime = RecordingRuntime::default();

    // A mismatched proof must fail closed: no kill, no event.
    let mut mismatched = root_binding("sage");
    mismatched["familiarId"] = json!("cody");
    let mismatched_body = json!({ "executionBinding": mismatched }).to_string();
    let rejected = handle_request_with_runtime(
        "POST",
        "/sessions/bound-kill/kill",
        temp_dir.path(),
        None,
        Some(&mismatched_body),
        &runtime,
    )?;
    assert_eq!(rejected.status, 409, "{}", rejected.body);
    let rejected_body: Value = serde_json::from_str(&rejected.body)?;
    assert_eq!(rejected_body["error"]["code"], "execution_binding_mismatch");
    assert!(runtime.kills.borrow().is_empty());
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    assert!(crate::store::list_events(&conn, "bound-kill")?.is_empty());

    // The exact matching proof is consumed and stripped: the runtime
    // only ever sees the session id, and the persisted event keeps its
    // pre-O2 `{"status":"killed"}` shape.
    let matching_body = json!({ "executionBinding": root_binding("sage") }).to_string();
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/bound-kill/kill",
        temp_dir.path(),
        None,
        Some(&matching_body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(runtime.kills.borrow().as_slice(), &["bound-kill"]);
    let events = crate::store::list_events(&conn, "bound-kill")?;
    let kill_event = events
        .iter()
        .find(|event| event.kind == "kill")
        .expect("kill event should be persisted");
    let payload: Value = serde_json::from_str(&kill_event.payload_json)?;
    assert_eq!(payload, json!({ "status": "killed" }));
    Ok(())
}

#[test]
fn bound_operations_reject_every_mismatched_root_field() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-root", "sage", Some(stored))?;

    // Every root-level field of the v1 object, substituted one at a
    // time with a syntactically valid but different value. Digests use
    // hex-only fill characters so they stay valid `sha256:` digests.
    let cases: Vec<(&str, &str, Value, &str)> = vec![
        (
            "principalRef",
            "principalRef",
            json!("principal:other"),
            "executionBinding.principalRef",
        ),
        (
            "familiarId",
            "familiarId",
            json!("cody"),
            "executionBinding.familiarId",
        ),
        (
            "familiarSnapshotDigest",
            "familiarSnapshotDigest",
            json!(digest('d')),
            "executionBinding.familiarSnapshotDigest",
        ),
        (
            "projectDigest",
            "projectDigest",
            json!(digest('e')),
            "executionBinding.projectDigest",
        ),
        (
            "graphId",
            "graphId",
            json!("graph-9"),
            "executionBinding.graphId",
        ),
        (
            "nodeId",
            "nodeId",
            json!("node-9"),
            "executionBinding.nodeId",
        ),
        (
            "attemptId",
            "attemptId",
            json!("attempt-9"),
            "executionBinding.attemptId",
        ),
        (
            "requestDigest",
            "requestDigest",
            json!(digest('f')),
            "executionBinding.requestDigest",
        ),
        (
            "policyRevision",
            "policyRevision",
            json!("policy:9"),
            "executionBinding.policyRevision",
        ),
        (
            "expiresAt",
            "expiresAt",
            json!("2099-06-01T00:00:00Z"),
            "executionBinding.expiresAt",
        ),
        (
            "delegationDigest",
            "delegationDigest",
            json!(digest('1')),
            "executionBinding.delegationDigest",
        ),
    ];

    for (label, field, new_value, expected_path) in &cases {
        let mut binding = root_binding("sage");
        binding[field] = new_value.clone();
        let forbidden = submitted_binding_values(&binding);
        for route in ["input", "kill"] {
            let body = bound_operation_body(route, &binding);
            let response = post_bound_operation(temp_dir.path(), "bound-root", route, &body)?;
            assert_binding_error_redacts(
                &response,
                409,
                "execution_binding_mismatch",
                &[expected_path],
                &forbidden,
            )
            .with_context(|| format!("field={label} route={route}"))?;
        }
    }

    // Presence mismatch: the stored `parent` is null, so supplying a
    // (validly shaped) non-null parent must mismatch on "parent" itself
    // rather than any nested field.
    let mut binding_with_parent = root_binding("sage");
    binding_with_parent["parent"] = json!({
        "sessionId": "parent-x",
        "graphId": "graph-x",
        "nodeId": "node-x",
        "attemptId": "attempt-x",
    });
    let forbidden = submitted_binding_values(&binding_with_parent);
    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding_with_parent);
        let response = post_bound_operation(temp_dir.path(), "bound-root", route, &body)?;
        assert_binding_error_redacts(
            &response,
            409,
            "execution_binding_mismatch",
            &["parent"],
            &forbidden,
        )
        .with_context(|| format!("field=parent route={route}"))?;
    }

    Ok(())
}

#[test]
fn bound_operations_reject_every_mismatched_parent_field() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored_value = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let stored =
        crate::execution_binding::parse(&stored_value).expect("fixture child binding should parse");
    insert_bound_session(temp_dir.path(), "bound-parent", "sage", Some(stored))?;

    let cases = [
        ("sessionId", "parent.sessionId"),
        ("graphId", "parent.graphId"),
        ("nodeId", "parent.nodeId"),
        ("attemptId", "parent.attemptId"),
    ];

    for (field, expected_path) in cases {
        let mut binding = stored_value.clone();
        binding["parent"][field] = json!("different-value");
        let forbidden = submitted_binding_values(&binding);
        for route in ["input", "kill"] {
            let body = bound_operation_body(route, &binding);
            let response = post_bound_operation(temp_dir.path(), "bound-parent", route, &body)?;
            assert_binding_error_redacts(
                &response,
                409,
                "execution_binding_mismatch",
                &[expected_path],
                &forbidden,
            )
            .with_context(|| format!("field=parent.{field} route={route}"))?;
        }
    }
    Ok(())
}

#[test]
fn bound_operations_reject_mixed_case_only_mismatches() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-case", "sage", Some(stored))?;
    let mut binding = root_binding("sage");
    binding["familiarId"] = json!("Sage");
    let forbidden = submitted_binding_values(&binding);

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response = post_bound_operation(temp_dir.path(), "bound-case", route, &body)?;
        assert_binding_error_redacts(
            &response,
            409,
            "execution_binding_mismatch",
            &["executionBinding.familiarId"],
            &forbidden,
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_operations_reject_absent_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-absent", "sage", Some(stored))?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/bound-absent/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
    )?;
    assert_binding_error(
        &input,
        400,
        "execution_binding_required",
        &["executionBinding"],
    )?;

    let kill = handle_request_with_body(
        "POST",
        "/sessions/bound-absent/kill",
        temp_dir.path(),
        None,
        Some("{}"),
    )?;
    assert_binding_error(
        &kill,
        400,
        "execution_binding_required",
        &["executionBinding"],
    )?;

    // No body at all must behave identically for a bound kill: an
    // absent body parses to `{}`, which still lacks `executionBinding`.
    let kill_no_body = handle_request_with_body(
        "POST",
        "/sessions/bound-absent/kill",
        temp_dir.path(),
        None,
        None,
    )?;
    assert_binding_error(
        &kill_no_body,
        400,
        "execution_binding_required",
        &["executionBinding"],
    )?;
    Ok(())
}

#[test]
fn bound_operations_reject_incomplete_proof_missing_root_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-incomplete", "sage", Some(stored))?;
    let mut binding = root_binding("sage");
    binding
        .as_object_mut()
        .expect("root binding fixture is an object")
        .remove("policyRevision");

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response = post_bound_operation(temp_dir.path(), "bound-incomplete", route, &body)?;
        assert_binding_error(
            &response,
            400,
            "execution_binding_required",
            &["executionBinding"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_operations_reject_incomplete_proof_missing_parent_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored_value = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let stored =
        crate::execution_binding::parse(&stored_value).expect("fixture child binding should parse");
    insert_bound_session(
        temp_dir.path(),
        "bound-incomplete-parent",
        "sage",
        Some(stored),
    )?;
    let mut binding = stored_value.clone();
    binding["parent"]
        .as_object_mut()
        .expect("parent fixture is an object")
        .remove("graphId");

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response =
            post_bound_operation(temp_dir.path(), "bound-incomplete-parent", route, &body)?;
        assert_binding_error(
            &response,
            400,
            "execution_binding_required",
            &["executionBinding.parent"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_operations_reject_extra_root_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-extra-root", "sage", Some(stored))?;
    let mut binding = root_binding("sage");
    binding["extra"] = json!(true);

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response = post_bound_operation(temp_dir.path(), "bound-extra-root", route, &body)?;
        assert_binding_error(
            &response,
            400,
            "execution_binding_invalid",
            &["executionBinding"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_operations_reject_extra_parent_member() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored_value = child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1");
    let stored =
        crate::execution_binding::parse(&stored_value).expect("fixture child binding should parse");
    insert_bound_session(temp_dir.path(), "bound-extra-parent", "sage", Some(stored))?;
    let mut binding = stored_value.clone();
    binding["parent"]["extra"] = json!(true);

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response = post_bound_operation(temp_dir.path(), "bound-extra-parent", route, &body)?;
        assert_binding_error(
            &response,
            400,
            "execution_binding_invalid",
            &["executionBinding.parent"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_operations_reject_malformed_non_object_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-malformed", "sage", Some(stored))?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/bound-malformed/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello","executionBinding":"not-an-object"}"#),
    )?;
    assert_binding_error(
        &input,
        400,
        "execution_binding_invalid",
        &["executionBinding"],
    )?;

    let kill = handle_request_with_body(
        "POST",
        "/sessions/bound-malformed/kill",
        temp_dir.path(),
        None,
        Some(r#"{"executionBinding":"not-an-object"}"#),
    )?;
    assert_binding_error(
        &kill,
        400,
        "execution_binding_invalid",
        &["executionBinding"],
    )?;
    Ok(())
}

#[test]
fn bound_operations_reject_unsupported_contract() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-unsupported", "sage", Some(stored))?;
    let mut binding = root_binding("sage");
    binding["contract"] = json!("psyche.execution_binding.v2");

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &binding);
        let response = post_bound_operation(temp_dir.path(), "bound-unsupported", route, &body)?;
        assert_binding_error(
            &response,
            400,
            "execution_binding_unsupported",
            &["executionBinding.contract"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_input_rejects_expired_exact_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let expired = expired_root_binding("sage");
    let stored = crate::execution_binding::parse(&expired).expect("expired binding still parses");
    insert_bound_session(temp_dir.path(), "bound-expired", "sage", Some(stored))?;
    let body = json!({
        "data": "hello",
        "executionBinding": expired,
        "requestAdoption": request_adoption("bound-expired-key", &digest('d')),
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/sessions/bound-expired/adopted-input",
        temp_dir.path(),
        None,
        Some(&body),
    )?;

    assert_binding_error(
        &response,
        409,
        "execution_binding_expired",
        &["executionBinding.expiresAt"],
    )?;
    Ok(())
}

#[test]
fn bound_input_expired_rejection_calls_no_runtime_or_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let expired = expired_root_binding("sage");
    let stored = crate::execution_binding::parse(&expired).expect("expired binding still parses");
    insert_bound_session(
        temp_dir.path(),
        "bound-expired-no-leak",
        "sage",
        Some(stored),
    )?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "data": "hello",
        "executionBinding": expired,
        "requestAdoption": request_adoption("bound-expired-no-leak-key", &digest('d')),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/bound-expired-no-leak/adopted-input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 409, "{}", response.body);
    assert!(runtime.inputs.borrow().is_empty());
    assert!(runtime.input_payloads.borrow().is_empty());
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    assert!(crate::store::list_events(&conn, "bound-expired-no-leak")?.is_empty());
    Ok(())
}

#[test]
fn bound_kill_accepts_expired_exact_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let expired = expired_root_binding("sage");
    let stored = crate::execution_binding::parse(&expired).expect("expired binding still parses");
    insert_bound_session(temp_dir.path(), "bound-expired-kill", "sage", Some(stored))?;
    let body = json!({ "executionBinding": expired }).to_string();

    let response = handle_request_with_body(
        "POST",
        "/sessions/bound-expired-kill/kill",
        temp_dir.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    let detail = handle_request("GET", "/sessions/bound-expired-kill", temp_dir.path(), None)?;
    assert!(detail.body.contains(r#""status":"killed""#));
    Ok(())
}

#[test]
fn bound_operations_unknown_session_wins_over_malformed_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/missing-bound/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello","executionBinding":"not-an-object"}"#),
    )?;
    assert_eq!(input.status, 404, "{}", input.body);
    let input_body: Value = serde_json::from_str(&input.body)?;
    assert_eq!(input_body["error"]["code"], "session_not_found");

    let kill = handle_request_with_body(
        "POST",
        "/sessions/missing-bound/kill",
        temp_dir.path(),
        None,
        Some(r#"{"executionBinding":"not-an-object"}"#),
    )?;
    assert_eq!(kill.status, 404, "{}", kill.body);
    let kill_body: Value = serde_json::from_str(&kill.body)?;
    assert_eq!(kill_body["error"]["code"], "session_not_found");
    Ok(())
}

#[test]
fn bound_operations_mismatch_wins_before_session_not_live() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session_with_options(
        temp_dir.path(),
        "bound-not-live",
        "sage",
        Some(stored),
        "completed",
        false,
    )?;
    let mut mismatched = root_binding("sage");
    mismatched["familiarId"] = json!("cody");

    for route in ["input", "kill"] {
        let body = bound_operation_body(route, &mismatched);
        let response = post_bound_operation(temp_dir.path(), "bound-not-live", route, &body)?;
        assert_binding_error(
            &response,
            409,
            "execution_binding_mismatch",
            &["executionBinding.familiarId"],
        )
        .with_context(|| format!("route={route}"))?;
    }
    Ok(())
}

#[test]
fn bound_kill_external_check_applies_after_proof() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session_with_options(
        temp_dir.path(),
        "bound-external",
        "sage",
        Some(stored),
        "running",
        true,
    )?;

    // A mismatched proof against a bound, external session must still
    // report the binding mismatch, not the external-session error:
    // proof enforcement runs before the existing external check.
    let mut mismatched = root_binding("sage");
    mismatched["familiarId"] = json!("cody");
    let mismatch_body = json!({ "executionBinding": mismatched }).to_string();
    let mismatch_response = handle_request_with_body(
        "POST",
        "/sessions/bound-external/kill",
        temp_dir.path(),
        None,
        Some(&mismatch_body),
    )?;
    assert_binding_error(
        &mismatch_response,
        409,
        "execution_binding_mismatch",
        &["executionBinding.familiarId"],
    )?;

    // An exact-matching proof clears the bound gate, so the existing
    // external check applies afterward exactly as it does today.
    let matching_body = json!({ "executionBinding": root_binding("sage") }).to_string();
    let matching_response = handle_request_with_body(
        "POST",
        "/sessions/bound-external/kill",
        temp_dir.path(),
        None,
        Some(&matching_body),
    )?;
    assert_eq!(matching_response.status, 422, "{}", matching_response.body);
    let body: Value = serde_json::from_str(&matching_response.body)?;
    assert_eq!(body["error"]["code"], "external_session_not_killable");
    Ok(())
}

#[test]
fn unbound_input_and_kill_reject_completed_sessions_as_not_live() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session_with_status(temp_dir.path(), "unbound-completed", "completed")?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/unbound-completed/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
    )?;
    let kill = handle_request(
        "POST",
        "/sessions/unbound-completed/kill",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(input.status, 409);
    assert_eq!(kill.status, 409);
    assert!(input.body.contains(r#""code":"session_not_live""#));
    assert!(kill.body.contains(r#""code":"session_not_live""#));
    Ok(())
}

#[test]
fn unbound_input_and_kill_reject_orphaned_sessions_as_not_live() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session_with_status(temp_dir.path(), "unbound-orphaned", "orphaned")?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/unbound-orphaned/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
    )?;
    let kill = handle_request(
        "POST",
        "/sessions/unbound-orphaned/kill",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(input.status, 409);
    assert_eq!(kill.status, 409);
    assert!(input.body.contains(r#""code":"session_not_live""#));
    assert!(kill.body.contains(r#""code":"session_not_live""#));
    Ok(())
}

#[test]
fn unbound_kill_ignores_execution_binding_shaped_body() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "unbound-kill-body")?;
    let runtime = RecordingRuntime::default();
    let body = json!({ "executionBinding": root_binding("sage") }).to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/unbound-kill-body/kill",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.kills.borrow().as_slice(),
        &["unbound-kill-body"],
        "executionBinding-shaped kill metadata remains ignored on an unbound session"
    );
    // Apart from rejecting the reserved O3 member, kill has no payload
    // boundary: the event keeps its pre-O2 `{"status":"killed"}` shape.
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    let events = crate::store::list_events(&conn, "unbound-kill-body")?;
    let kill_event = events
        .iter()
        .find(|event| event.kind == "kill")
        .expect("kill event should be persisted");
    let payload: Value = serde_json::from_str(&kill_event.payload_json)?;
    assert_eq!(payload, json!({ "status": "killed" }));
    Ok(())
}

#[test]
fn unbound_input_rechecks_a_handoff_after_successful_delivery() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = RecordingRuntime {
        registration: Some(Default::default()),
        ..Default::default()
    };
    insert_test_session(home.path(), "live")?;
    let send = || record_input(home.path(), "live", Some(r#"{"data":"hello"}"#), &runtime);
    assert_eq!(send()?.status, 202);

    let mut conn = store::open_store(&store_path(home.path()))?;
    let offer =
        store::create_handoff(&mut conn, "offer", "live", "{}", "{}", &current_timestamp())?;
    store::claim_handoff(
        &mut conn,
        &offer.id,
        offer.generation,
        "destination",
        "claim-key",
        &current_timestamp(),
    )?;
    let denied = send()?;
    assert_eq!(denied.status, 409);
    assert!(denied.body.contains("session_handoff_active"));
    assert_eq!(*runtime.inputs.borrow(), ["live:hello"]);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM session_input_leases", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn unbound_input_revalidates_the_store_before_reusing_a_connection() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = store_path(home.path());
    let runtime = RecordingRuntime {
        registration: Some(Default::default()),
        ..Default::default()
    };
    insert_test_session(home.path(), "live")?;
    let send = |data: &str| {
        record_input(
            home.path(),
            "live",
            Some(&json!({"data":data}).to_string()),
            &runtime,
        )
    };
    assert_eq!(send("first")?.status, 202);
    assert_eq!(send("second")?.status, 202);
    let conn = store::open_store(&path)?;
    assert_eq!(store::list_events(&conn, "live")?.len(), 2);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM session_input_leases", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    store::update_session_status(&conn, "live", "completed", Some(0), &current_timestamp())?;
    assert_eq!(send("stale")?.status, 409);
    store::update_session_status(&conn, "live", "running", None, &current_timestamp())?;
    assert_eq!(send("third")?.status, 202);
    drop(conn);
    std::fs::rename(&path, home.path().join("moved"))?;
    std::fs::write(&path, [])?;
    let error = send("replaced").expect_err("refuse replaced store");
    assert!(error.to_string().contains("replaced"), "{error:#}");
    assert_eq!(
        *runtime.inputs.borrow(),
        ["live:first", "live:second", "live:third"]
    );
    Ok(())
}

#[test]
fn unbound_input_strips_reserved_execution_binding_field() -> anyhow::Result<()> {
    // Regression (issue #728 Task 6, finding 4): `executionBinding` is
    // reserved metadata even on an unbound session. It must never reach
    // writer capacity checks, `SessionRuntime::send_input`, or the
    // persisted input event — but every other field, and unbound
    // input's existing precedence, is unaffected.
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "unbound-input-body")?;
    let runtime = RecordingRuntime::default();
    let body = json!({ "data": "hello", "executionBinding": root_binding("sage") }).to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/unbound-input-body/input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.input_payloads.borrow().as_slice(),
        &[json!({ "data": "hello" })],
        "executionBinding must never reach SessionRuntime::send_input, even unbound"
    );
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    let events = crate::store::list_events(&conn, "unbound-input-body")?;
    let input_event = events
        .iter()
        .find(|event| event.kind == "input")
        .expect("input event should be persisted");
    let payload: Value = serde_json::from_str(&input_event.payload_json)?;
    assert_eq!(
        payload,
        json!({ "data": "hello" }),
        "executionBinding must never reach the persisted input event, even unbound"
    );
    Ok(())
}

#[test]
fn unbound_input_strips_malformed_execution_binding_unvalidated() -> anyhow::Result<()> {
    // An unbound session never runs proof validation (§4 precedence
    // steps 2-4 are skipped entirely), so a syntactically malformed
    // `executionBinding` here must not be checked or rejected — it is
    // simply stripped, unvalidated, exactly like a well-formed one.
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "unbound-input-malformed")?;
    let runtime = RecordingRuntime::default();
    let body = json!({ "data": "hello", "executionBinding": "not-an-object" }).to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/unbound-input-malformed/input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.input_payloads.borrow().as_slice(),
        &[json!({ "data": "hello" })]
    );
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    let events = crate::store::list_events(&conn, "unbound-input-malformed")?;
    let input_event = events
        .iter()
        .find(|event| event.kind == "input")
        .expect("input event should be persisted");
    let payload: Value = serde_json::from_str(&input_event.payload_json)?;
    assert_eq!(payload, json!({ "data": "hello" }));
    Ok(())
}

#[test]
fn unbound_input_preserves_other_fields_and_precedence() -> anyhow::Result<()> {
    // Positive control paired with the two regressions above: only the
    // reserved `executionBinding` key is removed. Any other extraneous
    // field the caller sends alongside `data` reaches the runtime and
    // the persisted event unchanged, matching pre-O2 unbound behavior.
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "unbound-input-other-fields")?;
    let runtime = RecordingRuntime::default();
    let body = json!({ "data": "hello", "unrelatedField": "kept" }).to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/unbound-input-other-fields/input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.input_payloads.borrow().as_slice(),
        &[json!({ "data": "hello", "unrelatedField": "kept" })]
    );
    Ok(())
}

#[test]
fn input_and_kill_reject_bound_failures_without_runtime_or_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-no-leak", "sage", Some(stored))?;
    let runtime = RecordingRuntime::default();

    let mut mismatched = root_binding("sage");
    mismatched["familiarId"] = json!("cody");

    let cases: Vec<(&str, String)> = vec![
        ("input", json!({ "data": "hello" }).to_string()),
        (
            "input",
            json!({ "data": "hello", "executionBinding": "nope" }).to_string(),
        ),
        (
            "input",
            json!({ "data": "hello", "executionBinding": mismatched.clone() }).to_string(),
        ),
        ("kill", json!({}).to_string()),
        ("kill", json!({ "executionBinding": "nope" }).to_string()),
        (
            "kill",
            json!({ "executionBinding": mismatched.clone() }).to_string(),
        ),
    ];

    for (route, body) in cases {
        let response = handle_request_with_runtime(
            "POST",
            &format!("/sessions/bound-no-leak/{route}"),
            temp_dir.path(),
            None,
            Some(&body),
            &runtime,
        )?;
        assert!(
            response.status == 400 || response.status == 409,
            "expected a rejection for route={route} body={body}, got {}: {}",
            response.status,
            response.body
        );
    }

    assert!(runtime.inputs.borrow().is_empty());
    assert!(runtime.input_payloads.borrow().is_empty());
    assert!(runtime.kills.borrow().is_empty());
    let conn = crate::store::open_store(&store_path(temp_dir.path()))?;
    assert!(crate::store::list_events(&conn, "bound-no-leak")?.is_empty());
    Ok(())
}

#[test]
fn adopted_input_writer_capacity_sees_stripped_payload() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp_dir.path(), "bound-capacity", "sage", Some(stored))?;
    let runtime = CapacityObservingRuntime {
        payloads: std::cell::RefCell::new(Vec::new()),
    };
    let body = json!({
        "data": "hello",
        "executionBinding": root_binding("sage"),
        "requestAdoption": request_adoption("bound-capacity-key", &digest('d')),
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/bound-capacity/adopted-input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202, "{}", response.body);
    assert_eq!(
        runtime.payloads.borrow().as_slice(),
        &[json!({ "data": "hello" })],
        "writer capacity preflight must see only `data`, never `executionBinding`"
    );
    Ok(())
}

#[test]
fn adopted_input_request_adoption_event_correlation_is_internal() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(temp.path(), "adopted-input-first", "sage", Some(binding))?;
    let runtime = AdoptedInputRuntime::default();
    let body = adopted_input_body(
        binding_value.clone(),
        "adopted-input-first-key",
        &digest('d'),
    );

    let response = post_adopted_input(temp.path(), "adopted-input-first", &body, &runtime)?;

    assert_adopted_input_response(&response, 202, false)?;
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(
        runtime.payloads.lock().expect("payload lock").as_slice(),
        &[json!({ "data": "hello" })]
    );
    assert_eq!(
        runtime
            .capacity_payloads
            .lock()
            .expect("capacity payload lock")
            .as_slice(),
        &[json!({ "data": "hello" })]
    );
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-first")?,
        (1, 1, 0)
    );

    let conn = store::open_store(&store_path(temp.path()))?;
    let (adoption_id, event_adoption_id, payload_json): (String, String, String) = conn.query_row(
        "SELECT adoption.id, event.request_adoption_id, event.payload_json
             FROM request_adoptions AS adoption
             JOIN events AS event ON event.request_adoption_id = adoption.id
             WHERE adoption.operation = 'input' AND adoption.session_id = ?1",
        ["adopted-input-first"],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(event_adoption_id, adoption_id);
    assert_eq!(payload_json, r#"{"data":"hello"}"#);

    let public = handle_request(
        "GET",
        "/events?sessionId=adopted-input-first",
        temp.path(),
        None,
    )?;
    let public_body: Value = serde_json::from_str(&public.body)?;
    let public_events = public_body["events"]
        .as_array()
        .expect("public events response array");
    assert_eq!(public_events.len(), 1);
    assert!(public_events[0].get("request_adoption_id").is_none());
    assert!(public_events[0].get("requestAdoptionId").is_none());
    for forbidden in [
        "requestAdoption",
        "executionBinding",
        "adopted-input-first-key",
        digest('d').as_str(),
        adoption_id.as_str(),
    ] {
        assert!(
            !public.body.contains(forbidden),
            "public event leaked {forbidden}"
        );
    }
    Ok(())
}

#[test]
fn adopted_input_event_writer_preserves_internal_correlation() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(temp.path(), "adopted-input-writer", "sage", Some(binding))?;
    let writer = crate::event_writer::EventWriter::start(temp.path().to_path_buf())?;
    let runtime = WriterBackedRuntime::new(writer);
    let body = adopted_input_body(binding_value, "adopted-input-writer-key", &digest('d'));

    let response = post_adopted_input(temp.path(), "adopted-input-writer", &body, &runtime)?;

    assert_adopted_input_response(&response, 202, false)?;
    assert_eq!(
        runtime.inputs.borrow().as_slice(),
        &["adopted-input-writer:hello"]
    );
    let conn = store::open_store(&store_path(temp.path()))?;
    let correlated: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM events AS event
         JOIN request_adoptions AS adoption
           ON adoption.id = event.request_adoption_id
         WHERE event.session_id = 'adopted-input-writer'
           AND event.kind = 'input'
           AND adoption.operation = 'input'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(correlated, 1);
    Ok(())
}

#[test]
fn adopted_input_sequential_terminal_and_restart_replay_is_read_only() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(temp.path(), "adopted-input-replay", "sage", Some(binding))?;
    let runtime = AdoptedInputRuntime::default();
    let body = adopted_input_body(binding_value, "adopted-input-replay-key", &digest('d'));

    let first = post_adopted_input(temp.path(), "adopted-input-replay", &body, &runtime)?;
    assert_adopted_input_response(&first, 202, false)?;
    let conn = store::open_store(&store_path(temp.path()))?;
    store::update_session_status(
        &conn,
        "adopted-input-replay",
        "completed",
        Some(0),
        &current_timestamp(),
    )?;
    drop(conn);

    store::initialize_store(&store_path(temp.path()))?;
    let replay_runtime = AdoptedInputRuntime::default();
    let replay = post_adopted_input(temp.path(), "adopted-input-replay", &body, &replay_runtime)?;
    assert_adopted_input_response(&replay, 200, true)?;
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(replay_runtime.input_count(), 0);
    assert!(replay_runtime
        .capacity_payloads
        .lock()
        .expect("capacity payload lock")
        .is_empty());
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-replay")?,
        (1, 1, 0)
    );
    Ok(())
}

#[test]
fn adopted_input_expired_binding_exact_replay_precedes_expiry() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = expired_root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-expired-replay",
        "sage",
        Some(binding.clone()),
    )?;
    let adoption_value = request_adoption("adopted-input-expired-replay-key", &digest('d'));
    let adoption = crate::request_adoption::parse(&adoption_value)?;
    let conn = store::open_store(&store_path(temp.path()))?;
    store::insert_input_adoption(
        &conn,
        "adopted-input-expired-replay-id",
        "adopted-input-expired-replay",
        &adoption,
        &binding,
        &current_timestamp(),
    )?;
    drop(conn);
    let runtime = AdoptedInputRuntime::default();
    let body = json!({
        "data": "hello",
        "executionBinding": binding_value,
        "requestAdoption": adoption_value,
    });

    let replay = post_adopted_input(temp.path(), "adopted-input-expired-replay", &body, &runtime)?;

    assert_adopted_input_response(&replay, 200, true)?;
    assert_eq!(runtime.input_count(), 0);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-expired-replay")?,
        (1, 0, 0)
    );
    Ok(())
}

#[test]
fn adopted_input_concurrent_replay_runs_once() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-concurrent",
        "sage",
        Some(binding),
    )?;
    let body = adopted_input_body(binding_value, "adopted-input-concurrent-key", &digest('d'));
    let runtime = std::sync::Arc::new(AdoptedInputRuntime::default());
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut threads = Vec::new();
    for _ in 0..2 {
        let home = temp.path().to_path_buf();
        let body = body.clone();
        let runtime = std::sync::Arc::clone(&runtime);
        let barrier = std::sync::Arc::clone(&barrier);
        threads.push(std::thread::spawn(
            move || -> anyhow::Result<ApiResponse> {
                barrier.wait();
                post_adopted_input(&home, "adopted-input-concurrent", &body, runtime.as_ref())
            },
        ));
    }
    barrier.wait();
    let mut responses = threads
        .into_iter()
        .map(|thread| thread.join().expect("request thread"))
        .collect::<anyhow::Result<Vec<_>>>()?;
    responses.sort_by_key(|response| response.status);

    assert_adopted_input_response(&responses[0], 200, true)?;
    assert_adopted_input_response(&responses[1], 202, false)?;
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-concurrent")?,
        (1, 1, 0)
    );
    Ok(())
}

#[test]
fn adopted_input_global_key_conflicts_are_static_and_redacted() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let first_value = root_binding("sage");
    let mut second_value = root_binding("sage");
    second_value["attemptId"] = json!("attempt-2");
    let first_binding = crate::execution_binding::parse(&first_value)?;
    let second_binding = crate::execution_binding::parse(&second_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-conflict-1",
        "sage",
        Some(first_binding.clone()),
    )?;
    insert_bound_session(
        temp.path(),
        "retained-hidden-session",
        "sage",
        Some(second_binding.clone()),
    )?;
    let runtime = AdoptedInputRuntime::default();
    let first_body = adopted_input_body(first_value.clone(), "private-input-key", &digest('d'));
    let first = post_adopted_input(
        temp.path(),
        "adopted-input-conflict-1",
        &first_body,
        &runtime,
    )?;
    assert_adopted_input_response(&first, 202, false)?;

    let changed_digest = adopted_input_body(first_value.clone(), "private-input-key", &digest('e'));
    let changed_session =
        adopted_input_body(second_value.clone(), "private-input-key", &digest('d'));
    for (session_id, body) in [
        ("adopted-input-conflict-1", changed_digest),
        ("retained-hidden-session", changed_session),
    ] {
        let response = post_adopted_input(temp.path(), session_id, &body, &runtime)?;
        assert_adoption_error(
            &response,
            409,
            "request_adoption_conflict",
            "requestAdoption.key",
        )?;
        for secret in [
            "private-input-key",
            "retained-hidden-session",
            digest('d').as_str(),
            digest('e').as_str(),
            second_binding.attempt_id.as_str(),
        ] {
            assert!(
                !response.body.contains(secret),
                "conflict leaked a sensitive value"
            );
        }
    }

    let launch_adoption = crate::request_adoption::parse(&request_adoption(
        "private-launch-key",
        &second_binding.request_digest,
    ))?;
    let conn = store::open_store(&store_path(temp.path()))?;
    store::insert_launch_adoption(
        &conn,
        "private-launch-adoption-id",
        "retained-hidden-session",
        &launch_adoption,
        &second_binding,
        &current_timestamp(),
    )?;
    drop(conn);
    let cross_operation = adopted_input_body(first_value, "private-launch-key", &digest('d'));
    let response = post_adopted_input(
        temp.path(),
        "adopted-input-conflict-1",
        &cross_operation,
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        409,
        "request_adoption_conflict",
        "requestAdoption.key",
    )?;
    for secret in [
        "private-launch-key",
        "private-launch-adoption-id",
        "retained-hidden-session",
        second_binding.request_digest.as_str(),
    ] {
        assert!(
            !response.body.contains(secret),
            "conflict leaked a sensitive value"
        );
    }
    assert_eq!(runtime.input_count(), 1);
    Ok(())
}

#[test]
fn adopted_input_validates_o3_location_and_legacy_compatibility() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-validation",
        "sage",
        Some(binding),
    )?;
    insert_test_session(temp.path(), "legacy-unbound-input")?;
    let runtime = RecordingRuntime::default();

    let missing = json!({
        "data": "hello",
        "executionBinding": binding_value,
    });
    let response = post_adopted_input(temp.path(), "adopted-input-validation", &missing, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_required",
        "requestAdoption",
    )?;

    let mut malformed =
        adopted_input_body(root_binding("sage"), "malformed-input-key", &digest('d'));
    malformed["requestAdoption"]["extra"] = json!(true);
    let response = post_adopted_input(
        temp.path(),
        "adopted-input-validation",
        &malformed,
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption",
    )?;

    let legacy_bound = json!({
        "data": "hello",
        "executionBinding": root_binding("sage"),
    });
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/adopted-input-validation/input",
        temp.path(),
        None,
        Some(&legacy_bound.to_string()),
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_required",
        "requestAdoption",
    )?;

    let legacy_bound_with_adoption = adopted_input_body(
        root_binding("sage"),
        "wrong-legacy-bound-location",
        &digest('d'),
    );
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/adopted-input-validation/input",
        temp.path(),
        None,
        Some(&legacy_bound_with_adoption.to_string()),
        &runtime,
    )?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption",
    )?;

    let unbound_adopted = adopted_input_body(
        root_binding("sage"),
        "unbound-adopted-input-key",
        &digest('d'),
    );
    for route in ["adopted-input", "input"] {
        let response = handle_request_with_runtime(
            "POST",
            &format!("/sessions/legacy-unbound-input/{route}"),
            temp.path(),
            None,
            Some(&unbound_adopted.to_string()),
            &runtime,
        )?;
        assert_adoption_error(
            &response,
            400,
            "request_adoption_invalid",
            "executionBinding",
        )?;
    }

    let unbound = handle_request_with_runtime(
        "POST",
        "/sessions/legacy-unbound-input/input",
        temp.path(),
        None,
        Some(r#"{"data":"legacy","other":"preserved"}"#),
        &runtime,
    )?;
    assert_eq!(unbound.status, 202, "{}", unbound.body);
    assert_eq!(
        runtime.input_payloads.borrow().last(),
        Some(&json!({"data":"legacy","other":"preserved"}))
    );
    Ok(())
}

#[test]
fn adopted_input_mixed_invalid_o2_and_o3_returns_o2_static_error() -> anyhow::Result<()> {
    // Issue #728 Task 6, §4: when both O2 and O3 are structurally
    // invalid (and `data` is invalid too), the response must be O2's
    // static shape error — O2 is validated first in the adopted-input
    // route, before O3 or `data` are even inspected.
    let temp = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&root_binding("sage"))?;
    insert_bound_session(temp.path(), "mixed-invalid-o2-o3", "sage", Some(binding))?;
    let runtime = RecordingRuntime::default();

    let mut binding_value = root_binding("sage");
    binding_value["extra"] = json!(true); // O2: unknown root member (Invalid)
    let mut body = adopted_input_body(binding_value, "mixed-invalid-o2-o3-key", &digest('d'));
    body["requestAdoption"]["extra"] = json!(true); // O3 also invalid
    body["data"] = json!(7); // data also invalid

    let response = post_adopted_input(temp.path(), "mixed-invalid-o2-o3", &body, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "execution_binding_invalid",
        "executionBinding",
    )?;
    assert_no_adopted_input_side_effects(temp.path(), "mixed-invalid-o2-o3", &runtime)?;
    Ok(())
}

#[test]
fn adopted_input_valid_o2_invalid_o3_and_data_returns_o3_error() -> anyhow::Result<()> {
    // Issue #728 Task 6, §4: a structurally valid O2 with an invalid O3
    // and invalid `data` must return the O3 error — O3 precedes `data`.
    let temp = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&root_binding("sage"))?;
    insert_bound_session(
        temp.path(),
        "valid-o2-invalid-o3-data",
        "sage",
        Some(binding),
    )?;
    let runtime = RecordingRuntime::default();

    let mut body = adopted_input_body(
        root_binding("sage"),
        "valid-o2-invalid-o3-data-key",
        &digest('d'),
    );
    body["requestAdoption"]["extra"] = json!(true); // O3 invalid (unknown member)
    body["data"] = json!(42); // data also invalid (non-string)

    let response = post_adopted_input(temp.path(), "valid-o2-invalid-o3-data", &body, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption",
    )?;
    assert_no_adopted_input_side_effects(temp.path(), "valid-o2-invalid-o3-data", &runtime)?;
    Ok(())
}

#[test]
fn adopted_input_invalid_data_precedes_mismatched_stored_proof() -> anyhow::Result<()> {
    // Issue #728 Task 6, §4: valid O2 + O3 shape with invalid `data`
    // must return the `data` error even when the (structurally valid)
    // supplied O2 does not exactly match the session's stored proof —
    // `data` validation precedes the relationship-level exact-match
    // comparison.
    let temp = tempfile::tempdir()?;
    let stored = crate::execution_binding::parse(&root_binding("sage"))?;
    insert_bound_session(temp.path(), "data-precedes-mismatch", "sage", Some(stored))?;
    let runtime = RecordingRuntime::default();

    let mut mismatched_binding = root_binding("sage");
    mismatched_binding["graphId"] = json!("graph-does-not-match");
    let mut body = adopted_input_body(
        mismatched_binding,
        "data-precedes-mismatch-key",
        &digest('d'),
    );
    body.as_object_mut()
        .expect("body is an object")
        .remove("data");

    let response = post_adopted_input(temp.path(), "data-precedes-mismatch", &body, &runtime)?;
    assert_eq!(response.status, 400, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "invalid_request");
    assert_no_adopted_input_side_effects(temp.path(), "data-precedes-mismatch", &runtime)?;
    Ok(())
}

#[test]
fn adopted_input_missing_o3_after_invalid_o2_returns_o2_error() -> anyhow::Result<()> {
    // Issue #728 Task 6, §4: precedence must hold even when O3 is
    // entirely absent (not merely malformed) — an invalid O2 still
    // wins over the O3 `required` short-circuit, since O2 is validated
    // first regardless of what O3 does or doesn't contain.
    let temp = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&root_binding("sage"))?;
    insert_bound_session(temp.path(), "missing-o3-invalid-o2", "sage", Some(binding))?;
    let runtime = RecordingRuntime::default();

    let mut binding_value = root_binding("sage");
    binding_value["extra"] = json!(true);
    let body = json!({ "data": "hello", "executionBinding": binding_value });

    let response = post_adopted_input(temp.path(), "missing-o3-invalid-o2", &body, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "execution_binding_invalid",
        "executionBinding",
    )?;
    assert_no_adopted_input_side_effects(temp.path(), "missing-o3-invalid-o2", &runtime)?;
    Ok(())
}

#[test]
fn adopted_input_unbound_target_structural_failures_precede_relationship_error(
) -> anyhow::Result<()> {
    // Issue #728 Task 6, §4: an unbound target must still run full
    // structural O2/O3/data validation before the relationship
    // (bound-vs-unbound) check. Only a structurally valid request may
    // reach the documented `request_adoption_invalid` at
    // `executionBinding`.
    let temp = tempfile::tempdir()?;
    insert_test_session(temp.path(), "unbound-structural")?;
    let runtime = RecordingRuntime::default();

    // (a) malformed O2 + valid O3 + valid data -> O2 error.
    let mut malformed_binding = root_binding("sage");
    malformed_binding["extra"] = json!(true);
    let body_a = adopted_input_body(malformed_binding, "unbound-structural-a", &digest('d'));
    let response = post_adopted_input(temp.path(), "unbound-structural", &body_a, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "execution_binding_invalid",
        "executionBinding",
    )?;

    // (b) valid O2 shape + malformed O3 + valid data -> O3 error.
    let mut body_b = adopted_input_body(root_binding("sage"), "unbound-structural-b", &digest('d'));
    body_b["requestAdoption"]["extra"] = json!(true);
    let response = post_adopted_input(temp.path(), "unbound-structural", &body_b, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "requestAdoption",
    )?;

    // (c) valid O2 + valid O3 + invalid data -> data error.
    let mut body_c = adopted_input_body(root_binding("sage"), "unbound-structural-c", &digest('d'));
    body_c["data"] = json!(false);
    let response = post_adopted_input(temp.path(), "unbound-structural", &body_c, &runtime)?;
    assert_eq!(response.status, 400, "{}", response.body);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "invalid_request");

    assert_no_adopted_input_side_effects(temp.path(), "unbound-structural", &runtime)?;

    // (d) fully structurally valid O2 + O3 + data on an unbound target
    // -> the documented relationship error, unchanged, only now proven
    // to be reached after (a)-(c) would have failed closed first.
    let body_d = adopted_input_body(root_binding("sage"), "unbound-structural-d", &digest('d'));
    let response = post_adopted_input(temp.path(), "unbound-structural", &body_d, &runtime)?;
    assert_adoption_error(
        &response,
        400,
        "request_adoption_invalid",
        "executionBinding",
    )?;
    assert_no_adopted_input_side_effects(temp.path(), "unbound-structural", &runtime)?;
    Ok(())
}

#[test]
fn adopted_input_metadata_on_kill_is_invalid_before_o2_or_status() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&root_binding("sage"))?;
    insert_bound_session(temp.path(), "bound-kill-adoption", "sage", Some(binding))?;
    insert_test_session_with_status(temp.path(), "terminal-kill-adoption", "completed")?;
    let runtime = RecordingRuntime::default();
    let adoption = request_adoption("kill-metadata-key", &digest('d'));

    for (session_id, body) in [
        (
            "bound-kill-adoption",
            json!({"executionBinding": "malformed", "requestAdoption": adoption.clone()}),
        ),
        (
            "terminal-kill-adoption",
            json!({"requestAdoption": adoption.clone()}),
        ),
    ] {
        let response = handle_request_with_runtime(
            "POST",
            &format!("/sessions/{session_id}/kill"),
            temp.path(),
            None,
            Some(&body.to_string()),
            &runtime,
        )?;
        assert_adoption_error(
            &response,
            400,
            "request_adoption_invalid",
            "requestAdoption",
        )?;
    }
    assert!(runtime.kills.borrow().is_empty());
    assert_eq!(adoption_row_count(temp.path())?, 0);
    Ok(())
}

#[test]
fn adopted_input_precommit_denials_write_no_adoption() -> anyhow::Result<()> {
    let binding_value = root_binding("sage");

    let terminal = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session_with_options(
        terminal.path(),
        "adopted-input-terminal-denial",
        "sage",
        Some(binding),
        "completed",
        false,
    )?;
    let terminal_runtime = AdoptedInputRuntime::default();
    let response = post_adopted_input(
        terminal.path(),
        "adopted-input-terminal-denial",
        &adopted_input_body(
            binding_value.clone(),
            "adopted-input-terminal-denial-key",
            &digest('d'),
        ),
        &terminal_runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        "session_not_live"
    );
    assert_eq!(
        input_ledger_counts(terminal.path(), "adopted-input-terminal-denial")?,
        (0, 0, 0)
    );

    let capacity = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        capacity.path(),
        "adopted-input-capacity-denial",
        "sage",
        Some(binding),
    )?;
    let capacity_runtime = AdoptedInputRuntime {
        capacity_allowed: false,
        ..AdoptedInputRuntime::default()
    };
    let response = post_adopted_input(
        capacity.path(),
        "adopted-input-capacity-denial",
        &adopted_input_body(
            binding_value.clone(),
            "adopted-input-capacity-denial-key",
            &digest('d'),
        ),
        &capacity_runtime,
    )?;
    assert_eq!(response.status, 413, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        "input_too_large"
    );
    assert_eq!(
        input_ledger_counts(capacity.path(), "adopted-input-capacity-denial")?,
        (0, 0, 0)
    );

    let handoff = tempfile::tempdir()?;
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        handoff.path(),
        "adopted-input-handoff-denial",
        "sage",
        Some(binding),
    )?;
    let mut conn = store::open_store(&store_path(handoff.path()))?;
    let offered = store::create_handoff(
        &mut conn,
        "adopted-input-handoff",
        "adopted-input-handoff-denial",
        "{}",
        "{}",
        &current_timestamp(),
    )?;
    store::claim_handoff(
        &mut conn,
        &offered.id,
        offered.generation,
        "destination",
        "claim-key",
        &current_timestamp(),
    )?;
    drop(conn);
    let handoff_runtime = AdoptedInputRuntime::default();
    let response = post_adopted_input(
        handoff.path(),
        "adopted-input-handoff-denial",
        &adopted_input_body(
            binding_value,
            "adopted-input-handoff-denial-key",
            &digest('d'),
        ),
        &handoff_runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        "session_handoff_active"
    );
    assert_eq!(
        input_ledger_counts(handoff.path(), "adopted-input-handoff-denial")?,
        (0, 0, 0)
    );
    assert_eq!(terminal_runtime.input_count(), 0);
    assert_eq!(capacity_runtime.input_count(), 0);
    assert_eq!(handoff_runtime.input_count(), 0);
    Ok(())
}

#[test]
fn adopted_input_transaction_rechecks_handoff_after_precheck() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-handoff-race",
        "sage",
        Some(binding),
    )?;
    let mut conn = store::open_store(&store_path(temp.path()))?;
    let offered = store::create_handoff(
        &mut conn,
        "adopted-input-handoff-race-offer",
        "adopted-input-handoff-race",
        "{}",
        "{}",
        &current_timestamp(),
    )?;
    drop(conn);
    let home = temp.path().to_path_buf();
    let _hook = AdoptedInputPrecommitHookGuard::install(move || {
        let mut conn = store::open_store(&store_path(&home)).expect("open race store");
        store::claim_handoff(
            &mut conn,
            &offered.id,
            offered.generation,
            "race-destination",
            "race-claim-key",
            &current_timestamp(),
        )
        .expect("claim after precheck");
    });
    let runtime = AdoptedInputRuntime::default();

    let response = post_adopted_input(
        temp.path(),
        "adopted-input-handoff-race",
        &adopted_input_body(
            binding_value,
            "adopted-input-handoff-race-key",
            &digest('d'),
        ),
        &runtime,
    )?;

    assert_eq!(response.status, 409, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        "session_handoff_active"
    );
    assert_eq!(runtime.input_count(), 0);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-handoff-race")?,
        (0, 0, 0)
    );
    Ok(())
}

#[test]
fn adopted_input_transaction_rechecks_liveness_after_precheck() -> anyhow::Result<()> {
    for terminal_status in ["completed", "failed"] {
        let temp = tempfile::tempdir()?;
        let session_id = format!("adopted-input-{terminal_status}-race");
        let binding_value = root_binding("sage");
        let binding = crate::execution_binding::parse(&binding_value)?;
        insert_bound_session(temp.path(), &session_id, "sage", Some(binding))?;
        let key = format!("{session_id}-key");
        let body = adopted_input_body(binding_value, &key, &digest('d'));
        let home = temp.path().to_path_buf();
        let hook_session_id = session_id.clone();
        let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook_flag = std::sync::Arc::clone(&hook_ran);
        let _hook = AdoptedInputPrecommitHookGuard::install(move || {
            let conn = store::open_store(&store_path(&home)).expect("open liveness race store");
            store::update_session_status(
                &conn,
                &hook_session_id,
                terminal_status,
                None,
                &current_timestamp(),
            )
            .expect("transition session after outer liveness precheck");
            hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let runtime = AdoptedInputRuntime::default();

        let response = post_adopted_input(temp.path(), &session_id, &body, &runtime)?;

        assert!(hook_ran.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(response, session_not_live_response(&session_id)?);
        assert_eq!(runtime.input_count(), 0);
        assert_eq!(input_ledger_counts(temp.path(), &session_id)?, (0, 0, 0));
    }
    Ok(())
}

#[test]
fn adopted_input_transaction_treats_deleted_session_as_not_live() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let session_id = "adopted-input-deleted-race";
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(temp.path(), session_id, "sage", Some(binding))?;
    let body = adopted_input_body(
        binding_value,
        "adopted-input-deleted-race-key",
        &digest('d'),
    );
    let home = temp.path().to_path_buf();
    let _hook = AdoptedInputPrecommitHookGuard::install(move || {
        let conn = store::open_store(&store_path(&home)).expect("open deletion race store");
        assert_eq!(
            conn.execute(
                "DELETE FROM sessions WHERE id = ?1",
                ["adopted-input-deleted-race"],
            )
            .expect("delete session after outer liveness precheck"),
            1
        );
    });
    let runtime = AdoptedInputRuntime::default();

    let response = post_adopted_input(temp.path(), session_id, &body, &runtime)?;

    assert_eq!(response, session_not_live_response(session_id)?);
    assert_eq!(runtime.input_count(), 0);
    assert_eq!(input_ledger_counts(temp.path(), session_id)?, (0, 0, 0));
    Ok(())
}

#[test]
fn adopted_input_liveness_precedes_handoff_when_both_race() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let session_id = "adopted-input-liveness-handoff-race";
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(temp.path(), session_id, "sage", Some(binding))?;
    let mut conn = store::open_store(&store_path(temp.path()))?;
    let offered = store::create_handoff(
        &mut conn,
        "adopted-input-liveness-handoff-offer",
        session_id,
        "{}",
        "{}",
        &current_timestamp(),
    )?;
    drop(conn);
    let body = adopted_input_body(
        binding_value,
        "adopted-input-liveness-handoff-key",
        &digest('d'),
    );
    let home = temp.path().to_path_buf();
    let _hook = AdoptedInputPrecommitHookGuard::install(move || {
        let mut conn = store::open_store(&store_path(&home)).expect("open combined race store");
        store::claim_handoff(
            &mut conn,
            &offered.id,
            offered.generation,
            "race-destination",
            "race-claim-key",
            &current_timestamp(),
        )
        .expect("claim handoff after outer precheck");
        store::update_session_status(
            &conn,
            "adopted-input-liveness-handoff-race",
            "completed",
            Some(0),
            &current_timestamp(),
        )
        .expect("complete session after outer liveness precheck");
    });
    let runtime = AdoptedInputRuntime::default();

    let response = post_adopted_input(temp.path(), session_id, &body, &runtime)?;

    assert_eq!(response, session_not_live_response(session_id)?);
    assert_eq!(runtime.input_count(), 0);
    assert_eq!(input_ledger_counts(temp.path(), session_id)?, (0, 0, 0));
    Ok(())
}

#[test]
fn adopted_input_postcommit_failures_are_retained_redacted_and_not_retried() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-runtime-failure",
        "sage",
        Some(binding),
    )?;
    let key = "private-runtime-input-key";
    let body = adopted_input_body(binding_value.clone(), key, &digest('d'));
    let secret = format!("{key} {} {} hello", digest('d'), binding_value);
    let runtime = AdoptedInputRuntime {
        failure: Some(secret.clone()),
        ..AdoptedInputRuntime::default()
    };

    let failed = post_adopted_input(
        temp.path(),
        "adopted-input-runtime-failure",
        &body,
        &runtime,
    )?;

    assert_eq!(failed.status, 500, "{}", failed.body);
    let failed_body: Value = serde_json::from_str(&failed.body)?;
    assert_eq!(failed_body["error"]["code"], "send_input_failed");
    assert_eq!(
        failed_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    for forbidden in [
        key,
        digest('d').as_str(),
        "hello",
        "adopted-input-runtime-failure",
        secret.as_str(),
    ] {
        assert!(
            !failed.body.contains(forbidden),
            "failure leaked {forbidden}"
        );
    }
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-runtime-failure")?,
        (1, 0, 0)
    );

    let replay_runtime = AdoptedInputRuntime::default();
    let replay = post_adopted_input(
        temp.path(),
        "adopted-input-runtime-failure",
        &body,
        &replay_runtime,
    )?;
    assert_adopted_input_response(&replay, 200, true)?;
    assert_eq!(replay_runtime.input_count(), 0);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-runtime-failure")?,
        (1, 0, 0)
    );
    Ok(())
}

#[test]
fn adopted_input_event_and_cleanup_failure_preserves_event_error() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-event-failure",
        "sage",
        Some(binding),
    )?;
    let conn = store::open_store(&store_path(temp.path()))?;
    conn.execute_batch(
        "CREATE TRIGGER adopted_input_test_fail_event
         BEFORE INSERT ON events BEGIN
           SELECT RAISE(FAIL, 'blocked adopted input event');
         END;
         CREATE TRIGGER adopted_input_test_fail_release
         BEFORE DELETE ON session_input_leases BEGIN
           SELECT RAISE(FAIL, 'blocked adopted input lease release');
         END;",
    )?;
    drop(conn);
    let runtime = AdoptedInputRuntime::default();
    let body = adopted_input_body(
        binding_value,
        "adopted-input-event-failure-key",
        &digest('d'),
    );

    let failed = post_adopted_input(temp.path(), "adopted-input-event-failure", &body, &runtime)?;

    assert_eq!(failed.status, 500, "{}", failed.body);
    let failed_body: Value = serde_json::from_str(&failed.body)?;
    assert_eq!(failed_body["error"]["code"], "event_persistence_failed");
    assert_eq!(
        failed_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-event-failure")?,
        (1, 0, 1)
    );

    let replay_runtime = AdoptedInputRuntime::default();
    let replay = post_adopted_input(
        temp.path(),
        "adopted-input-event-failure",
        &body,
        &replay_runtime,
    )?;
    assert_adopted_input_response(&replay, 200, true)?;
    assert_eq!(replay_runtime.input_count(), 0);
    Ok(())
}

#[test]
fn adopted_input_lease_release_failure_is_marked_and_not_retried() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-release-failure",
        "sage",
        Some(binding),
    )?;
    let conn = store::open_store(&store_path(temp.path()))?;
    conn.execute_batch(
        "CREATE TRIGGER adopted_input_test_fail_release_only
         BEFORE DELETE ON session_input_leases BEGIN
           SELECT RAISE(FAIL, 'blocked adopted input lease release');
         END;",
    )?;
    drop(conn);
    let runtime = AdoptedInputRuntime::default();
    let body = adopted_input_body(
        binding_value,
        "adopted-input-release-failure-key",
        &digest('d'),
    );

    let failed = post_adopted_input(
        temp.path(),
        "adopted-input-release-failure",
        &body,
        &runtime,
    )?;

    assert_eq!(failed.status, 500, "{}", failed.body);
    let failed_body: Value = serde_json::from_str(&failed.body)?;
    assert_eq!(failed_body["error"]["code"], "input_lease_release_failed");
    assert_eq!(
        failed_body["error"]["details"],
        json!({"adopted": true, "delivery": "not_asserted"})
    );
    assert_eq!(runtime.input_count(), 1);
    assert_eq!(
        input_ledger_counts(temp.path(), "adopted-input-release-failure")?,
        (1, 1, 1)
    );

    let replay_runtime = AdoptedInputRuntime::default();
    let replay = post_adopted_input(
        temp.path(),
        "adopted-input-release-failure",
        &body,
        &replay_runtime,
    )?;
    assert_adopted_input_response(&replay, 200, true)?;
    assert_eq!(replay_runtime.input_count(), 0);
    Ok(())
}

#[test]
fn adopted_input_holds_no_sqlite_writer_across_gate_or_runtime() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let binding_value = root_binding("sage");
    let binding = crate::execution_binding::parse(&binding_value)?;
    insert_bound_session(
        temp.path(),
        "adopted-input-short-writers",
        "sage",
        Some(binding),
    )?;
    let hook_ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_flag = std::sync::Arc::clone(&hook_ran);
    let home = temp.path().to_path_buf();
    let _hook = AdoptedInputBeforeGateHookGuard::install(move || {
        let conn = store::open_store(&store_path(&home)).expect("open concurrent writer");
        conn.execute(
            "UPDATE sessions SET updated_at = updated_at
             WHERE id = 'adopted-input-short-writers'",
            [],
        )
        .expect("no SQLite writer may span adoption gate acquisition");
        hook_flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let runtime = AdoptedInputRuntime {
        write_during_runtime: Some(temp.path().to_path_buf()),
        ..AdoptedInputRuntime::default()
    };

    let response = post_adopted_input(
        temp.path(),
        "adopted-input-short-writers",
        &adopted_input_body(
            binding_value,
            "adopted-input-short-writers-key",
            &digest('d'),
        ),
        &runtime,
    )?;

    assert_adopted_input_response(&response, 202, false)?;
    assert!(hook_ran.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(runtime.input_count(), 1);
    Ok(())
}
