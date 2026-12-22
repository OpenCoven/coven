mod adoption;
mod events;
mod familiars_and_memory;
mod routing_and_control;
mod sessions;
mod threads;

mod power_loss_cases {
    use super::*;
    include!("../../api_power_loss_tests.rs");
}
mod identity_route_cases {
    use super::*;
    include!("../../api_identity_route_tests.rs");
}
pub(super) mod output_auto_cases {
    use super::*;
    include!("../../api_output_auto_tests.rs");
}
mod coven_calls_cases {
    use super::*;
    include!("../../api_coven_calls_tests.rs");
}
pub(in crate::api::tests) use super::*;

fn doctor_boundary_request(home: &Path, authority: RequestAuthority) -> Result<ApiResponse> {
    handle_request_with_runtime_and_authority(
        "POST",
        "/api/v1/actions",
        home,
        None,
        Some(r#"{"action":"coven.automations.doctor.v1"}"#),
        &NoopSessionRuntime,
        authority,
    )
}

struct TestWorker<T> {
    completion: std::sync::mpsc::Receiver<T>,
    handle: std::thread::JoinHandle<()>,
    description: &'static str,
}

impl<T: Send + 'static> TestWorker<T> {
    fn spawn(description: &'static str, work: impl FnOnce() -> T + Send + 'static) -> Self {
        let (sender, completion) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let result = work();
            let _ = sender.send(result);
        });
        Self {
            completion,
            handle,
            description,
        }
    }

    fn wait(self) -> Result<T> {
        match self.completion.recv_timeout(TEST_SYNC_TIMEOUT) {
            Ok(result) => {
                self.handle.join().unwrap_or_else(|_| {
                    panic!("{} panicked after reporting completion", self.description)
                });
                Ok(result)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.handle
                    .join()
                    .unwrap_or_else(|_| panic!("{} panicked", self.description));
                anyhow::bail!("{} exited without reporting completion", self.description)
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => anyhow::bail!(
                "timed out after {TEST_SYNC_TIMEOUT:?} waiting for {}",
                self.description
            ),
        }
    }
}

thread_local! {
    /// Backing storage for the parent-correlation failpoint (issue #728
    /// BLOCKER 1, final review). Thread-local so parallel `cargo test`
    /// threads never see each other's installed hook, and each test
    /// starts with `None` — the failpoint call in `launch_session` is a
    /// silent no-op for every test that never installs one.
    pub(super) static PARENT_CORRELATION_FAILPOINT: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
    pub(super) static ADOPTED_LAUNCH_MAINTENANCE_ACQUIRED_HOOK:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
    pub(super) static ADOPTED_INPUT_BEFORE_GATE_HOOK:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
    pub(super) static ADOPTED_INPUT_PRECOMMIT_HOOK:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// RAII installer for [`PARENT_CORRELATION_FAILPOINT`]. Clears the hook
/// on drop (including on test panic/unwind) so one test's failpoint can
/// never leak into another that happens to reuse the same test thread.
struct ParentCorrelationFailpointGuard;

impl ParentCorrelationFailpointGuard {
    fn install(hook: impl FnMut() + 'static) -> Self {
        PARENT_CORRELATION_FAILPOINT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

impl Drop for ParentCorrelationFailpointGuard {
    fn drop(&mut self) {
        PARENT_CORRELATION_FAILPOINT.with(|cell| *cell.borrow_mut() = None);
    }
}

struct AdoptedLaunchMaintenanceAcquiredHookGuard;

impl AdoptedLaunchMaintenanceAcquiredHookGuard {
    fn install(hook: impl FnOnce() + 'static) -> Self {
        ADOPTED_LAUNCH_MAINTENANCE_ACQUIRED_HOOK
            .with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

impl Drop for AdoptedLaunchMaintenanceAcquiredHookGuard {
    fn drop(&mut self) {
        ADOPTED_LAUNCH_MAINTENANCE_ACQUIRED_HOOK.with(|cell| *cell.borrow_mut() = None);
    }
}

struct AdoptedInputBeforeGateHookGuard;

impl AdoptedInputBeforeGateHookGuard {
    fn install(hook: impl FnOnce() + 'static) -> Self {
        ADOPTED_INPUT_BEFORE_GATE_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

impl Drop for AdoptedInputBeforeGateHookGuard {
    fn drop(&mut self) {
        ADOPTED_INPUT_BEFORE_GATE_HOOK.with(|cell| *cell.borrow_mut() = None);
    }
}

struct AdoptedInputPrecommitHookGuard;

impl AdoptedInputPrecommitHookGuard {
    fn install(hook: impl FnOnce() + 'static) -> Self {
        ADOPTED_INPUT_PRECOMMIT_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
        Self
    }
}

impl Drop for AdoptedInputPrecommitHookGuard {
    fn drop(&mut self) {
        ADOPTED_INPUT_PRECOMMIT_HOOK.with(|cell| *cell.borrow_mut() = None);
    }
}

struct LaunchAdoptionKeyMissHookGuard;

impl LaunchAdoptionKeyMissHookGuard {
    fn install(hook: impl FnOnce() + 'static) -> Self {
        store::set_launch_adoption_key_miss_test_hook(Some(Box::new(hook)));
        Self
    }
}

impl Drop for LaunchAdoptionKeyMissHookGuard {
    fn drop(&mut self) {
        store::set_launch_adoption_key_miss_test_hook(None);
    }
}

fn afs_project(dir: &Path) -> String {
    let root = dir.join("project");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    root.to_string_lossy().into_owned()
}

fn afs_overlay_for(coven_home: &Path, session: &serde_json::Value) -> coven_afs::OverlayFs {
    let id = session["id"].as_str().unwrap();
    let fingerprint = session["base"]["fingerprint"].as_str().unwrap();
    coven_afs::OverlayFs::open(
        coven_home.join("afs/sessions").join(format!("{id}.db")),
        coven_home
            .join("afs/bases")
            .join(format!("{fingerprint}.db")),
    )
    .unwrap()
}

struct BlockingTimeoutRuntime {
    calls: std::sync::atomic::AtomicUsize,
    started: std::sync::mpsc::SyncSender<()>,
    release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
}

struct TerminalDuringKillRuntime {
    coven_home: std::path::PathBuf,
    calls: std::sync::atomic::AtomicUsize,
}

impl SessionRuntime for TerminalDuringKillRuntime {
    fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _: &str, _: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::ensure!(call == 0, "duplicate runtime stop");
        let conn = store::open_store(&store_path(&self.coven_home))?;
        let stop_fences: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM automation_stop_fences
             WHERE session_id = ?1 AND owner = 'cancellation'",
            [session_id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            stop_fences == 1,
            "cancellation must hold its stop fence before the terminal observation"
        );
        anyhow::ensure!(
            store::update_session_terminal_if_active(
                &conn,
                session_id,
                "completed",
                Some(0),
                &current_timestamp(),
            )?,
            "the runtime race must terminalize an active session"
        );
        Ok(())
    }
}

fn assert_failed_stop_restart_recovery(already_ambiguous: bool) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        "adopt:cancel:cancellation-target:base-failed-recovery",
        &run_id,
        &attempt_id,
        &session_id,
        "do not authorize retry after an unknown stop",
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
        "failed",
        Some(1),
        &current_timestamp(),
    )?);
    if already_ambiguous {
        crate::automations::runner::mark_terminal_stop_for_recovery(
            &conn,
            &run_id,
            &session_id,
            "stop outcome lost before cancellation finalization",
            UtcTime::now(),
        )
        .map_err(anyhow::Error::msg)?;
    }
    if already_ambiguous {
        let before_expiry = crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
            .map_err(anyhow::Error::msg)?;
        assert_eq!(
            before_expiry.failed, 0,
            "pending cancellation must adopt its recovery outcome before aggregate settlement"
        );
    }
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'stopping'",
        rusqlite::params![
            "adopt:cancel:cancellation-target:base-failed-recovery",
            expired
        ],
    )?;
    conn.execute(
        "UPDATE automation_stop_fences
         SET execution_expires_at = ?2
         WHERE operation_key = ?1",
        rusqlite::params![
            "adopt:cancel:cancellation-target:base-failed-recovery",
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

    let recovered = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(recovered.status, 200, "{}", recovered.body);
    let recovered: Value = serde_json::from_str(&recovered.body)?;
    assert_eq!(recovered["event"]["payload"]["status"], "recovery_required");
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let states: (String, String, String) = conn.query_row(
        "SELECT r.status, o.state, a.state FROM automation_runs r
         JOIN automation_occurrences o ON o.id = r.occurrence_id
         JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
        [&run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(
        states,
        (
            "running".into(),
            "recovery_required".into(),
            "ambiguous".into()
        )
    );
    let retried = crate::automations::attempt_retry::execute_attempt_retry(
        &conn,
        json!({
            "action": crate::automations::attempt_retry::RETRY_ACTION,
            "adoptionKey": "adopt:retry:unknown-failed-stop", "runId": run_id,
            "priorAttemptNumber": 1, "priorDisposition": "failed"
        }),
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    assert!(matches!(
        retried,
        crate::automations::attempt_retry::RetryExecution::Rejected(_)
    ));
    let attempts: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_attempts WHERE run_id = ?1",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(attempts, 1);
    let fences = |conn: &rusqlite::Connection| -> rusqlite::Result<i64> {
        conn.query_row(
            "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
            [&run_id],
            |row| row.get(0),
        )
    };
    assert_eq!(fences(&conn)?, 1, "the unknown stop keeps its fence");
    assert_eq!(
        crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
            .map_err(anyhow::Error::msg)?
            .failed,
        1
    );
    assert_eq!(
        fences(&conn)?,
        0,
        "settlement releases the cancellation's fence"
    );
    let final_attempt: String = conn.query_row(
        "SELECT state FROM automation_attempts WHERE id = ?1",
        [&attempt_id],
        |row| row.get(0),
    )?;
    assert_eq!(final_attempt, "ambiguous");
    Ok(())
}

fn assert_reconciled_cancellation_of_a_failed_run(retry_window: bool) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let adoption_key = "adopt:cancel:cancellation-target:failed-before-fence";
    let body = cancellation_body(
        adoption_key,
        &run_id,
        &attempt_id,
        &session_id,
        "stop it before the retry window",
    );
    crate::automations::cancellation::set_before_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash after the cancellation reservation")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(crashed.is_err(), "the fixture must simulate a crash");

    // The session fails on its own while the cancellation is still
    // `requested`. With a deadline ahead, settlement holds the run for an
    // operator retry; without one, it settles the run failed.
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    if !retry_window {
        conn.execute(
            "UPDATE automation_runs SET timeout_at = NULL WHERE id = ?1",
            [&run_id],
        )?;
    }
    assert!(store::update_session_terminal_if_active(
        &conn,
        &session_id,
        "failed",
        Some(1),
        &current_timestamp(),
    )?);
    crate::automations::runner::settle_finished_runs(&conn, UtcTime::now())
        .map_err(anyhow::Error::msg)?;
    let read_run = || -> rusqlite::Result<(String, String)> {
        conn.query_row(
            "SELECT r.status, a.state FROM automation_runs r
             JOIN automation_attempts a ON a.run_id = r.id WHERE r.id = ?1",
            [&run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
    };
    let settled = if retry_window { "running" } else { "failed" };
    assert_eq!(read_run()?, (settled.into(), "failed".into()));
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state = 'requested'",
        rusqlite::params![adoption_key, expired],
    )?;
    crate::automations::cancellation::reconcile_expired_cancellations(
        &conn,
        &NoopSessionRuntime,
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    let cancellation: String = conn.query_row(
        "SELECT state FROM automation_cancellations WHERE adoption_key = ?1",
        [adoption_key],
        |row| row.get(0),
    )?;
    assert_eq!(cancellation, "rejected");
    assert_eq!(read_run()?, (settled.into(), "failed".into()));
    drop(conn);

    let replayed = post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)?;
    assert_eq!(replayed.status, 422, "{}", replayed.body);
    let replayed: Value = serde_json::from_str(&replayed.body)?;
    assert_eq!(replayed["error"]["code"], "ILLEGAL_TRANSITION");
    assert_eq!(
        replayed["error"]["message"],
        "the targeted automation attempt is no longer cancellable"
    );
    Ok(())
}

/// The run's occurrence, run, cancellation and attempts.
type RecoveryState = (String, String, String, Vec<(i64, String)>);

fn recovery_state(conn: &rusqlite::Connection, run_id: &str) -> anyhow::Result<RecoveryState> {
    let (occurrence, run, cancellation) = conn.query_row(
        "SELECT o.state, r.status, c.state FROM automation_runs r
         JOIN automation_occurrences o ON o.id = r.occurrence_id
         JOIN automation_cancellations c ON c.run_id = r.id
         WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let mut statement = conn.prepare(
        "SELECT attempt_number, state FROM automation_attempts
         WHERE run_id = ?1 ORDER BY attempt_number",
    )?;
    let attempts = statement
        .query_map([run_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok((occurrence, run, cancellation, attempts))
}

fn stop_fences(conn: &rusqlite::Connection, run_id: &str) -> anyhow::Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM automation_stop_fences WHERE run_id = ?1",
        [run_id],
        |row| row.get(0),
    )?)
}

fn attempts(states: &[&str]) -> Vec<(i64, String)> {
    (1..)
        .zip(states)
        .map(|(number, state)| (number, (*state).to_owned()))
        .collect()
}

fn recovery_state_of(
    occurrence: &str,
    run: &str,
    cancellation: &str,
    attempt_states: &[&str],
) -> RecoveryState {
    (
        occurrence.to_owned(),
        run.to_owned(),
        cancellation.to_owned(),
        attempts(attempt_states),
    )
}

fn retry_recovery(
    conn: &rusqlite::Connection,
    occurrence_id: &str,
    adoption_key: &str,
) -> anyhow::Result<crate::automations::recovery::RecoveryExecution> {
    crate::automations::recovery::execute_occurrence_recovery(
        conn,
        json!({
            "action": crate::automations::recovery::RECOVER_ACTION,
            "adoptionKey": adoption_key,
            "occurrenceId": occurrence_id,
            "evidenceDetermination": "retry_with_new_attempt",
            "statement": "The report is idempotent."
        }),
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)
}

/// One scheduler pass's cancellation and settlement work, after the
/// cancellation's lease.
fn pass_after_cancellation_lease(
    conn: &rusqlite::Connection,
    adoption_key: &str,
) -> anyhow::Result<usize> {
    let expired = (UtcTime::now() - jiff::SignedDuration::from_mins(1)).rfc3339_offset();
    conn.execute(
        "UPDATE automation_cancellations
         SET execution_expires_at = ?2
         WHERE adoption_key = ?1 AND state IN ('requested', 'stopping')",
        rusqlite::params![adoption_key, expired],
    )?;
    let reconciled = crate::automations::cancellation::reconcile_expired_cancellations(
        conn,
        &NoopSessionRuntime,
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    crate::automations::runner::settle_finished_runs(conn, UtcTime::now())
        .map_err(anyhow::Error::msg)?;
    Ok(reconciled)
}

fn dispatch_retry(conn: &rusqlite::Connection, run_id: &str) -> anyhow::Result<()> {
    let now = UtcTime::now();
    assert!(crate::automations::occurrences::claim_due_occurrence(
        conn,
        "cancellation-target",
        "daemon",
        60,
        now,
    )
    .map_err(anyhow::Error::msg)?
    .is_some());
    let report = crate::automations::runner::dispatch_claimed_occurrences_with_clock(
        conn,
        &NoopSessionRuntime,
        now,
        || now,
    )
    .map_err(anyhow::Error::msg)?;
    assert_eq!(report.dispatched, [run_id], "{:?}", report.failed);
    Ok(())
}

/// Starts a run, then crashes its cancellation after it marked its attempt
/// ambiguous and before its answer. The restart's containment leaves the
/// session `killed` or `orphaned`. Returns the run, attempt and occurrence.
fn crash_cancellation_after_its_ambiguity(
    adoption_key: &str,
    session_status: &str,
) -> anyhow::Result<(tempfile::TempDir, String, String, String)> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let body = cancellation_body(
        adoption_key,
        &run_id,
        &attempt_id,
        &session_id,
        "stop the report",
    );
    crate::automations::cancellation::set_after_stop_fence_test_hook(Some(Box::new(|| {
        panic!("synthetic crash after durable stop ownership")
    })));
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        post_cancellation(temp_dir.path(), &body, &NoopSessionRuntime)
    }));
    assert!(crashed.is_err(), "the fixture must simulate a crash");
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    crate::automations::runner::mark_unconfirmed_attempt_stop_for_recovery(
        &conn,
        &run_id,
        &attempt_id,
        "cancellation stop outcome was not durably recorded",
        UtcTime::now(),
    )
    .map_err(anyhow::Error::msg)?;
    if session_status == "killed" {
        assert!(store::update_session_terminal_if_active(
            &conn,
            &session_id,
            "killed",
            None,
            &current_timestamp(),
        )?);
    } else {
        store::mark_running_sessions_orphaned(&conn, &current_timestamp())?;
    }
    let occurrence_id: String = conn.query_row(
        "SELECT occurrence_id FROM automation_runs WHERE id = ?1",
        [&run_id],
        |row| row.get(0),
    )?;
    assert_eq!(
        recovery_state(&conn, &run_id)?,
        recovery_state_of("recovery_required", "running", "stopping", &["ambiguous"])
    );
    assert_eq!(stop_fences(&conn, &run_id)?, 1);
    Ok((temp_dir, run_id, attempt_id, occurrence_id))
}

fn assert_owner_recovery_waits_for_a_pending_cancellation(
    session_status: &str,
) -> anyhow::Result<()> {
    use crate::automations::recovery::RecoveryExecution;

    let adoption_key = "adopt:cancel:cancellation-target:recover-while-pending";
    let (temp_dir, run_id, _, occurrence_id) =
        crash_cancellation_after_its_ambiguity(adoption_key, session_status)?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let crashed_state =
        recovery_state_of("recovery_required", "running", "stopping", &["ambiguous"]);

    // The owner's retry waits while the cancellation is unresolved. Its
    // refusal is stored under its key and changes nothing else.
    let RecoveryExecution::Rejected(refusal) =
        retry_recovery(&conn, &occurrence_id, "adopt:recover:while-pending")?
    else {
        panic!("recovery ran under a pending cancellation");
    };
    assert_eq!(
        serde_json::to_value(&refusal)?["code"],
        json!("CANCEL_PENDING")
    );
    assert_eq!(recovery_state(&conn, &run_id)?, crashed_state);
    assert_eq!(stop_fences(&conn, &run_id)?, 1);
    let stored: String = conn.query_row(
        "SELECT outcome FROM automation_command_adoptions WHERE adoption_key = ?1",
        ["adopt:recover:while-pending"],
        |row| row.get(0),
    )?;
    assert_eq!(stored, "rejected");

    // The pass after the lease answers the cancellation.
    assert_eq!(pass_after_cancellation_lease(&conn, adoption_key)?, 1);
    if session_status == "killed" {
        // Its ended session settles the ambiguous run failed in the same
        // pass (#1461), and the owner has nothing left to retry.
        assert_eq!(
            recovery_state(&conn, &run_id)?,
            recovery_state_of("failed", "failed", "recovery_required", &["ambiguous"])
        );
        assert_eq!(stop_fences(&conn, &run_id)?, 0);
        let RecoveryExecution::Rejected(refusal) =
            retry_recovery(&conn, &occurrence_id, "adopt:recover:after-settlement")?
        else {
            panic!("recovered a settled occurrence");
        };
        assert_eq!(
            serde_json::to_value(&refusal)?["code"],
            json!("ILLEGAL_TRANSITION")
        );
        return Ok(());
    }
    assert_eq!(
        recovery_state(&conn, &run_id)?,
        recovery_state_of(
            "recovery_required",
            "running",
            "recovery_required",
            &["ambiguous"]
        )
    );
    assert_eq!(stop_fences(&conn, &run_id)?, 1);

    // Then the retry runs, and nothing marks it.
    let RecoveryExecution::Success { .. } =
        retry_recovery(&conn, &occurrence_id, "adopt:recover:after-reconcile")?
    else {
        panic!("recovery refused after the cancellation was answered");
    };
    dispatch_retry(&conn, &run_id)?;
    let retried = recovery_state_of(
        "running",
        "running",
        "recovery_required",
        &["ambiguous", "started"],
    );
    assert_eq!(recovery_state(&conn, &run_id)?, retried);
    assert_eq!(pass_after_cancellation_lease(&conn, adoption_key)?, 0);
    assert_eq!(recovery_state(&conn, &run_id)?, retried);
    assert_eq!(stop_fences(&conn, &run_id)?, 0);
    Ok(())
}

impl SessionRuntime for BlockingTimeoutRuntime {
    fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _: &str, _: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _: &str) -> Result<()> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.started.send(())?;
        self.release
            .lock()
            .map_err(|_| anyhow::anyhow!("release channel mutex poisoned"))?
            .recv()?;
        Ok(())
    }
}

struct HealthRuntime;

impl SessionRuntime for HealthRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        Some(crate::event_writer::EventWriterHealth {
            state: "pressured".to_string(),
            queued_events: 3,
            queued_bytes: 4096,
            capacity_bytes: 2 * 1024 * 1024,
            dropped_output_events: 1,
            dropped_output_bytes: 256,
            connection_opens: 1,
            transactions: 4,
            committed_events: 20,
            last_error: None,
        })
    }
}

fn sqlite_file_contents(coven_home: &Path) -> anyhow::Result<Vec<Option<Vec<u8>>>> {
    ["coven.sqlite3", "coven.sqlite3-wal", "coven.sqlite3-shm"]
        .into_iter()
        .map(|file_name| {
            let path = coven_home.join(file_name);
            if path.exists() {
                Ok(Some(std::fs::read(path)?))
            } else {
                Ok(None)
            }
        })
        .collect()
}

fn start_running_automation_for_cancellation(
) -> anyhow::Result<(tempfile::TempDir, String, String, String)> {
    let temp_dir = tempfile::tempdir()?;
    let create_body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:cancellation-target:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "cancellation-target",
            "name": "Cancellation target",
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "retry": {
                "maxAttempts": 2,
                "backoffPolicy": "none",
                "retryableClasses": ["runtime_unavailable"]
            },
            "runtime": "coven-code",
            "cwd": "/work/project",
            "familiarId": "charm",
            "prompt": "Wait for cancellation."
        }
    })
    .to_string();
    let created = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&create_body),
    )?;
    assert_eq!(created.status, 200, "{}", created.body);

    let run_body = json!({
        "action": "coven.automations.run",
        "id": "cancellation-target"
    })
    .to_string();
    let started = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&run_body),
    )?;
    assert_eq!(started.status, 200, "{}", started.body);
    let started: Value = serde_json::from_str(&started.body)?;
    let run_id = started["event"]["payload"]["runId"]
        .as_str()
        .context("run action must return a run id")?
        .to_string();
    let session_id = started["event"]["payload"]["sessionId"]
        .as_str()
        .context("run action must return a runtime correlation")?
        .to_string();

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
    assert_eq!(history.status, 200, "{}", history.body);
    let history: Value = serde_json::from_str(&history.body)?;
    let attempt_id = history["event"]["payload"]["runs"][0]["attempts"][0]["id"]
        .as_str()
        .context("running automation must expose its current attempt")?
        .to_string();
    Ok((temp_dir, run_id, attempt_id, session_id))
}

fn cancellation_body(
    adoption_key: &str,
    run_id: &str,
    attempt_id: &str,
    session_id: &str,
    reason: &str,
) -> String {
    json!({
        "action": "coven.automations.run.cancel.v1",
        "adoptionKey": adoption_key,
        "runId": run_id,
        "attemptId": attempt_id,
        "runtimeCorrelation": { "sessionId": session_id },
        "scope": "run",
        "reason": reason,
        "requestedBy": { "principalId": "operator:aria" }
    })
    .to_string()
}

fn post_cancellation(
    coven_home: &std::path::Path,
    body: &str,
    runtime: &dyn SessionRuntime,
) -> anyhow::Result<ApiResponse> {
    handle_request_with_runtime(
        "POST",
        "/api/v1/actions",
        coven_home,
        None,
        Some(body),
        runtime,
    )
}

fn cancellation_history(coven_home: &std::path::Path) -> anyhow::Result<Value> {
    let history_body = json!({
        "action": "coven.automations.runs",
        "id": "cancellation-target"
    })
    .to_string();
    let history = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        coven_home,
        None,
        Some(&history_body),
    )?;
    assert_eq!(history.status, 200, "{}", history.body);
    Ok(serde_json::from_str(&history.body)?)
}

fn assert_rejected_cancellation_preserves_live_attempt(
    coven_home: &std::path::Path,
    rejected: ApiResponse,
    run_id: &str,
    attempt_id: &str,
    session_id: &str,
) -> anyhow::Result<()> {
    assert_eq!(
        rejected.status, 422,
        "ILLEGAL_TRANSITION is pinned to HTTP 422 by the frozen v1 error map: {}",
        rejected.body
    );
    let rejected: Value = serde_json::from_str(&rejected.body)?;
    assert_eq!(rejected["error"]["code"], "ILLEGAL_TRANSITION");

    let history = cancellation_history(coven_home)?;
    let run = &history["event"]["payload"]["runs"][0];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["sessionId"], session_id);
    assert_eq!(run["status"], "running");
    assert_eq!(run["attempts"][0]["id"], attempt_id);
    assert_eq!(run["attempts"][0]["state"], "started");
    Ok(())
}

struct UnconfirmedCancellationStopRuntime;

impl SessionRuntime for UnconfirmedCancellationStopRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
        unreachable!("the cancellation test starts its run with the noop runtime")
    }

    fn send_input(&self, _session_id: &str, _payload: &serde_json::Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
        anyhow::bail!("synthetic runtime did not confirm cancellation")
    }
}

// -- Execution-binding launch correlation (issue #728 Task 3) --------

fn digest(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

fn root_binding(familiar_id: &str) -> Value {
    json!({
        "contract": crate::execution_binding::CONTRACT,
        "principalRef": "principal:operator",
        "familiarId": familiar_id,
        "familiarSnapshotDigest": digest('a'),
        "projectDigest": digest('b'),
        "graphId": "graph-1",
        "nodeId": "node-1",
        "attemptId": "attempt-1",
        "requestDigest": digest('c'),
        "policyRevision": "policy:7",
        "expiresAt": "2099-01-01T00:00:00Z",
        "parent": null,
        "delegationDigest": null
    })
}

fn request_adoption(key: &str, request_digest: &str) -> Value {
    json!({
        "contract": crate::request_adoption::CONTRACT,
        "key": key,
        "requestDigest": request_digest,
    })
}

fn adopted_launch_body(project_root: &Path, familiar_id: &str, binding: Value, key: &str) -> Value {
    let request_digest = binding["requestDigest"]
        .as_str()
        .expect("binding request digest")
        .to_string();
    json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello adopted coven",
        "familiarId": familiar_id,
        "executionBinding": binding,
        "requestAdoption": request_adoption(key, &request_digest),
    })
}

fn post_adopted_launch(
    coven_home: &Path,
    body: &Value,
    runtime: &dyn SessionRuntime,
) -> anyhow::Result<ApiResponse> {
    handle_request_with_runtime(
        "POST",
        "/api/v1/adopted-sessions",
        coven_home,
        None,
        Some(&body.to_string()),
        runtime,
    )
}

fn adoption_row_count(coven_home: &Path) -> anyhow::Result<usize> {
    let conn = store::open_store(&store_path(coven_home))?;
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM request_adoptions", [], |row| {
        row.get(0)
    })?;
    Ok(count.try_into()?)
}

fn assert_adopted_launch_store_ready(coven_home: &Path) -> anyhow::Result<()> {
    // Unlike open_store, this cannot hide cold-start migration work in a
    // request-readiness deadline. Real daemon startup initializes first.
    let conn = store::open_initialized_store(&store_path(coven_home))?;
    assert!(store::list_sessions(&conn)?.is_empty());
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM request_adoptions", [], |row| {
        row.get(0)
    })?;
    assert_eq!(count, 0);
    Ok(())
}

fn assert_adoption_error(
    response: &ApiResponse,
    status: u16,
    code: &str,
    field: &str,
) -> anyhow::Result<()> {
    assert_eq!(response.status, status, "{}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], code, "{}", response.body);
    assert_eq!(
        body["error"]["details"],
        json!({ "fields": [field] }),
        "{}",
        response.body
    );
    Ok(())
}

fn persist_committed_adopted_session(
    coven_home: &Path,
    id: &str,
    project_root: &Path,
    status: &str,
    created_at: &str,
    binding_value: &Value,
    adoption_value: &Value,
) -> anyhow::Result<()> {
    let binding = crate::execution_binding::parse(binding_value)
        .expect("committed fixture binding must parse");
    let adoption = crate::request_adoption::parse(adoption_value)
        .expect("committed fixture adoption must parse");
    let mut conn = store::open_store(&store_path(coven_home))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let record = store::SessionRecord {
        id: id.to_string(),
        project_root: project_root.to_string_lossy().into_owned(),
        harness: "codex".to_string(),
        title: "committed adopted launch".to_string(),
        status: status.to_string(),
        exit_code: None,
        archived_at: None,
        created_at: created_at.to_string(),
        updated_at: created_at.to_string(),
        conversation_id: None,
        familiar_id: Some(binding.familiar_id.clone()),
        execution_binding: Some(binding.clone()),
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&tx, &record)?;
    store::insert_launch_adoption(
        &tx,
        &format!("adoption-{id}"),
        id,
        &adoption,
        &binding,
        created_at,
    )?;
    tx.commit()?;
    Ok(())
}

/// A child binding referencing `parent_session_id`. `graph_id`/`node_id`/
/// `attempt_id` are the submitted `parent.*` correlation fields — tests
/// vary these independently from the stored parent's own fields to probe
/// each mismatch path.
fn child_binding(
    familiar_id: &str,
    parent_session_id: &str,
    graph_id: &str,
    node_id: &str,
    attempt_id: &str,
) -> Value {
    json!({
        "contract": crate::execution_binding::CONTRACT,
        "principalRef": "principal:operator",
        "familiarId": familiar_id,
        "familiarSnapshotDigest": digest('a'),
        "projectDigest": digest('b'),
        "graphId": "graph-2",
        "nodeId": "node-2",
        "attemptId": "attempt-2",
        "requestDigest": digest('d'),
        "policyRevision": "policy:7",
        "expiresAt": "2099-01-01T00:00:00Z",
        "parent": {
            "sessionId": parent_session_id,
            "graphId": graph_id,
            "nodeId": node_id,
            "attemptId": attempt_id,
        },
        "delegationDigest": digest('e')
    })
}

/// Directly persists a session row already carrying a stored
/// `execution_binding`, standing in for a previously-launched bound
/// parent session without re-running the full launch path.
fn insert_bound_session(
    coven_home: &Path,
    id: &str,
    familiar_id: &str,
    binding: Option<crate::execution_binding::ExecutionBinding>,
) -> anyhow::Result<()> {
    insert_bound_session_with_options(coven_home, id, familiar_id, binding, "running", false)
}

/// Like [`insert_bound_session`], but allows overriding `status` and
/// `external` so bound-operation precedence tests (issue #728 Task 4)
/// can exercise a bound session that is not-live or externally
/// registered without re-running the full launch path.
fn insert_bound_session_with_options(
    coven_home: &Path,
    id: &str,
    familiar_id: &str,
    binding: Option<crate::execution_binding::ExecutionBinding>,
    status: &str,
    external: bool,
) -> anyhow::Result<()> {
    let conn = crate::store::open_store(&store_path(coven_home))?;
    let now = current_timestamp();
    let record = crate::store::SessionRecord {
        id: id.to_string(),
        project_root: "/repo".to_string(),
        harness: "codex".to_string(),
        title: "parent session".to_string(),
        status: status.to_string(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: Some(familiar_id.to_string()),
        execution_binding: binding,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external,
        transcript_path: None,
    };
    crate::store::insert_session(&conn, &record)?;
    Ok(())
}

fn assert_no_row_and_no_launch(
    coven_home: &Path,
    runtime: &RecordingRuntime,
) -> anyhow::Result<()> {
    assert_no_new_row_and_no_launch(coven_home, runtime, 0)
}

/// Like [`assert_no_row_and_no_launch`], but tolerant of `existing_rows`
/// session rows already present before the rejected launch (e.g. a
/// pre-seeded bound or unbound parent session).
fn assert_no_new_row_and_no_launch(
    coven_home: &Path,
    runtime: &RecordingRuntime,
    existing_rows: usize,
) -> anyhow::Result<()> {
    assert!(
        runtime.launches.borrow().is_empty(),
        "a rejected bound launch must not invoke the runtime"
    );
    let conn = store::open_store(&store_path(coven_home))?;
    assert_eq!(
        store::list_sessions(&conn)?.len(),
        existing_rows,
        "a rejected bound launch must not insert a session row"
    );
    Ok(())
}

fn assert_binding_error(
    response: &ApiResponse,
    status: u16,
    code: &str,
    expected_fields: &[&str],
) -> anyhow::Result<()> {
    assert_eq!(response.status, status, "{}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], code, "{}", response.body);
    assert_eq!(
        body["error"]["details"]["fields"],
        json!(expected_fields),
        "{}",
        response.body
    );
    Ok(())
}

/// Every opaque identifier/digest value a submitted `executionBinding`
/// proof carries, at both the root and nested `parent` levels. Skips
/// `contract`, a fixed constant name rather than caller-supplied
/// content. Used to prove a mismatch response never echoes any
/// submitted value back to the caller (§7), regardless of which single
/// field was substituted to produce the mismatch.
fn submitted_binding_values(binding: &Value) -> Vec<String> {
    let object = binding
        .as_object()
        .expect("binding fixture must be a JSON object");
    let mut values = Vec::new();
    for (key, value) in object {
        if key == "contract" {
            continue;
        }
        match value {
            Value::String(string) => values.push(string.clone()),
            Value::Object(parent) => {
                for parent_value in parent.values() {
                    if let Value::String(string) = parent_value {
                        values.push(string.clone());
                    }
                }
            }
            _ => {}
        }
    }
    values
}

/// Extends [`assert_binding_error`] with a redaction check (issue #728
/// Task 4, §7): asserts `details` names only the static `fields` path
/// array — never a sibling key carrying a value or digest — and that
/// none of `forbidden` (the opaque identifier/digest values the proof
/// under test submitted) appear anywhere in the raw serialized response
/// body.
/// Recursively collects every JSON string leaf under `value`, used to
/// compare parsed response content against forbidden submitted values by
/// exact match rather than raw substring search (a raw substring search
/// would false-positive on fixed message text that merely happens to
/// contain a short opaque value as a fragment, e.g. `"sage"` inside
/// `"message"`).
fn collect_json_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(string) => out.push(string.clone()),
        Value::Array(items) => {
            for item in items {
                collect_json_strings(item, out);
            }
        }
        Value::Object(map) => {
            for value in map.values() {
                collect_json_strings(value, out);
            }
        }
        _ => {}
    }
}

fn assert_binding_error_redacts(
    response: &ApiResponse,
    status: u16,
    code: &str,
    expected_fields: &[&str],
    forbidden: &[String],
) -> anyhow::Result<()> {
    assert_binding_error(response, status, code, expected_fields)?;
    let body: Value = serde_json::from_str(&response.body)?;
    let details = body["error"]["details"]
        .as_object()
        .expect("details must be a JSON object");
    assert_eq!(
        details.keys().collect::<Vec<_>>(),
        vec!["fields"],
        "details must name only the mismatched field path, never a value: {}",
        response.body
    );
    let mut leaves = Vec::new();
    collect_json_strings(&body, &mut leaves);
    for value in forbidden {
        assert!(
            !value.is_empty(),
            "forbidden value under test must not be empty"
        );
        assert!(
            !leaves.iter().any(|leaf| leaf == value),
            "response body must not leak submitted value {value:?}: {}",
            response.body
        );
    }
    Ok(())
}

fn bound_launch_body(project_root: &Path, familiar_id: &str, binding: Value) -> String {
    json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": familiar_id,
        "executionBinding": binding,
    })
    .to_string()
}

fn post_adopted_bound_body(
    coven_home: &Path,
    body: &str,
    runtime: &dyn SessionRuntime,
) -> anyhow::Result<ApiResponse> {
    let mut payload: Value = serde_json::from_str(body)?;
    if payload.get("requestAdoption").is_none() {
        let request_digest = payload
            .get("executionBinding")
            .and_then(|binding| binding.get("requestDigest"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| digest('c'));
        let key_digest = Sha256::digest(body.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        payload["requestAdoption"] =
            request_adoption(&format!("api-test:{key_digest}"), &request_digest);
    }
    post_adopted_launch(coven_home, &payload, runtime)
}

fn run_bound_launch(
    temp_dir: &tempfile::TempDir,
    project_root: &Path,
    familiar_id: &str,
    binding: Value,
) -> anyhow::Result<(ApiResponse, RecordingRuntime)> {
    let runtime = RecordingRuntime::default();
    let body = bound_launch_body(project_root, familiar_id, binding);
    let response = post_adopted_bound_body(temp_dir.path(), &body, &runtime)?;
    Ok((response, runtime))
}

/// Builds a minimal bound `SessionRecord` for a child session correlated
/// against `parent`, for tests that exercise `store::insert_session`
/// directly rather than through the full launch route.
fn test_child_session_record(
    id: &str,
    familiar_id: &str,
    parent: &crate::execution_binding::ExecutionBindingParent,
) -> crate::store::SessionRecord {
    let now = current_timestamp();
    crate::store::SessionRecord {
        id: id.to_string(),
        project_root: "/repo".to_string(),
        harness: "codex".to_string(),
        title: "child session".to_string(),
        status: "running".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: Some(familiar_id.to_string()),
        execution_binding: Some(crate::execution_binding::ExecutionBinding {
            contract: crate::execution_binding::CONTRACT.to_string(),
            principal_ref: "principal:operator".to_string(),
            familiar_id: familiar_id.to_string(),
            familiar_snapshot_digest: digest('a'),
            project_digest: digest('b'),
            graph_id: "graph-2".to_string(),
            node_id: "node-2".to_string(),
            attempt_id: "attempt-2".to_string(),
            request_digest: digest('d'),
            policy_revision: "policy:7".to_string(),
            expires_at: "2099-01-01T00:00:00Z".to_string(),
            parent: Some(parent.clone()),
            delegation_digest: Some(digest('e')),
        }),
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    }
}

#[derive(Default)]
struct RecordingRuntime {
    registration: Option<store::registration::RegistrationWriter>,
    launches: std::cell::RefCell<Vec<SessionLaunch>>,
    inputs: std::cell::RefCell<Vec<String>>,
    // Retains the exact `send_input` payload (issue #728 Task 4) so
    // bound-operation tests can assert `executionBinding` never reaches
    // the runtime, not just that a `data` string was recorded.
    input_payloads: std::cell::RefCell<Vec<Value>>,
    kills: std::cell::RefCell<Vec<String>>,
}

#[derive(Default)]
struct ConcurrentRecordingRuntime {
    launches: Mutex<Vec<SessionLaunch>>,
}

impl ConcurrentRecordingRuntime {
    fn launch_count(&self) -> usize {
        self.launches.lock().expect("launches lock").len()
    }
}

impl SessionRuntime for ConcurrentRecordingRuntime {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launches
            .lock()
            .expect("launches lock")
            .push(launch.clone());
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct RetainingWriterRuntime {
    launches: std::sync::atomic::AtomicUsize,
    writer: Mutex<Option<crate::maintenance_gate::WriterLease>>,
}

impl RetainingWriterRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn release_writer(&self) -> anyhow::Result<()> {
        let writer = self
            .writer
            .lock()
            .expect("retained writer lock")
            .take()
            .context("runtime did not retain a maintenance writer")?;
        drop(writer);
        Ok(())
    }
}

impl SessionRuntime for RetainingWriterRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        anyhow::bail!("adopted git launch did not transfer its maintenance writer")
    }

    fn launch_session_with_writer(
        &self,
        _launch: &SessionLaunch,
        writer: crate::maintenance_gate::WriterLease,
    ) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut retained = self.writer.lock().expect("retained writer lock");
        anyhow::ensure!(
            retained.is_none(),
            "runtime received a second maintenance writer"
        );
        *retained = Some(writer);
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

enum CommitWindowEvent {
    Entered,
    Finished,
}

struct CommitWindowCompletion(std::sync::mpsc::Sender<CommitWindowEvent>);

impl Drop for CommitWindowCompletion {
    fn drop(&mut self) {
        let _ = self.0.send(CommitWindowEvent::Finished);
    }
}

fn spawn_commit_window_launch(
    home: PathBuf,
    body: Value,
    runtime: std::sync::Arc<CommitWindowRuntime>,
) -> std::thread::JoinHandle<Result<ApiResponse>> {
    std::thread::spawn(move || {
        // Also announce an early return/panic, so readiness cannot hang
        // when launch fails before reaching the runtime seam.
        let _finished = CommitWindowCompletion(runtime.entered.clone());
        post_adopted_launch(&home, &body, runtime.as_ref())
    })
}

struct CommitWindowRuntime {
    launches: std::sync::atomic::AtomicUsize,
    entered: std::sync::mpsc::Sender<CommitWindowEvent>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

struct BlockingEstablishedRuntime {
    launches: std::sync::atomic::AtomicUsize,
    callbacks: std::sync::atomic::AtomicUsize,
    kills: std::sync::atomic::AtomicUsize,
    entered: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    released: (Mutex<bool>, std::sync::Condvar),
}

impl BlockingEstablishedRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn callback_count(&self) -> usize {
        self.callbacks.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn kill_count(&self) -> usize {
        self.kills.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for BlockingEstablishedRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        anyhow::bail!("adopted launch used the legacy runtime entrypoint")
    }

    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        drop(writer);
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.callbacks
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        ownership_established()?;
        if let Some(entered) = self.entered.lock().expect("entered lock").take() {
            let _ = entered.send(launch.id.clone());
        }
        let (released, ready) = &self.released;
        let mut released = released.lock().expect("release lock");
        while !*released {
            released = ready.wait(released).expect("release wait");
        }
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        self.kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (released, ready) = &self.released;
        *released.lock().expect("release lock") = true;
        ready.notify_all();
        Ok(())
    }
}

impl CommitWindowRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for CommitWindowRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.entered
            .send(CommitWindowEvent::Entered)
            .context("announce runtime entry")?;
        self.release
            .lock()
            .expect("release lock")
            .recv()
            .context("wait for runtime release")?;
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct TerminalAdoptedRuntime {
    coven_home: PathBuf,
    launches: std::sync::atomic::AtomicUsize,
}

impl TerminalAdoptedRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for TerminalAdoptedRuntime {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let conn = store::open_store(&store_path(&self.coven_home))?;
        store::update_session_status(
            &conn,
            &launch.id,
            "completed",
            Some(0),
            &current_timestamp(),
        )
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct RetainedOwnershipRuntime {
    coven_home: PathBuf,
    launches: std::sync::atomic::AtomicUsize,
    kills: std::sync::atomic::AtomicUsize,
    winning_status: Option<&'static str>,
}

impl RetainedOwnershipRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn kill_count(&self) -> usize {
        self.kills.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for RetainedOwnershipRuntime {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(status) = self.winning_status {
            let conn = store::open_store(&store_path(&self.coven_home))?;
            store::update_session_status(&conn, &launch.id, status, None, &current_timestamp())?;
        }
        Err(anyhow::Error::new(
            crate::daemon::RuntimeOwnershipRetainedError,
        ))
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        self.kills.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

struct FailingAdoptedRuntime {
    launches: std::sync::atomic::AtomicUsize,
    secret: String,
    observed: Mutex<Vec<String>>,
}

impl FailingAdoptedRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for FailingAdoptedRuntime {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.observed
            .lock()
            .expect("observed lock")
            .push(format!("{launch:?}"));
        anyhow::bail!("{}", self.secret)
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct StatusPersistenceFailRuntime {
    coven_home: PathBuf,
    launches: std::sync::atomic::AtomicUsize,
    callbacks: std::sync::atomic::AtomicUsize,
    fail_runtime: bool,
    retain_runtime_ownership: bool,
}

impl StatusPersistenceFailRuntime {
    fn launch_count(&self) -> usize {
        self.launches.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn callback_count(&self) -> usize {
        self.callbacks.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for StatusPersistenceFailRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let conn = store::open_store(&store_path(&self.coven_home))?;
        conn.execute_batch(
            "CREATE TRIGGER adopted_launch_test_block_status
             BEFORE UPDATE OF status ON sessions
             BEGIN
               SELECT RAISE(FAIL, 'blocked adopted launch status persistence');
             END;",
        )?;
        if self.retain_runtime_ownership {
            return Err(anyhow::Error::new(
                crate::daemon::RuntimeOwnershipRetainedError,
            ));
        }
        if self.fail_runtime {
            anyhow::bail!("runtime failed while status persistence was blocked");
        }
        Ok(())
    }

    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        drop(writer);
        let result = self.launch_session(launch);
        let retained = result.as_ref().err().is_some_and(|error| {
            error
                .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
                .is_some()
        });
        if result.is_ok() || retained {
            self.callbacks
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            ownership_established()?;
        }
        result
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct WriterBackedRuntime {
    writer: crate::event_writer::EventWriter,
    inputs: std::cell::RefCell<Vec<String>>,
    input_output: Option<String>,
    input_error: Option<&'static str>,
}

impl WriterBackedRuntime {
    fn new(writer: crate::event_writer::EventWriter) -> Self {
        Self {
            writer,
            inputs: std::cell::RefCell::new(Vec::new()),
            input_output: None,
            input_error: None,
        }
    }
}

impl SessionRuntime for RecordingRuntime {
    fn registration_writer(&self) -> Option<&store::registration::RegistrationWriter> {
        self.registration.as_ref()
    }

    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.launches.borrow_mut().push(launch.clone());
        Ok(())
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        self.input_payloads.borrow_mut().push(payload.clone());
        let data = payload
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.inputs
            .borrow_mut()
            .push(format!("{session_id}:{data}"));
        Ok(())
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        self.kills.borrow_mut().push(session_id.to_string());
        Ok(())
    }
}

impl SessionRuntime for WriterBackedRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        let data = payload
            .get("data")
            .and_then(Value::as_str)
            .unwrap_or_default();
        self.inputs
            .borrow_mut()
            .push(format!("{session_id}:{data}"));
        if let Some(output) = self.input_output.as_ref() {
            assert!(!self.writer.record_output(session_id, output.clone())?);
        }
        if let Some(error) = self.input_error {
            anyhow::bail!(error);
        }
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn record_session_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Result<()>> {
        Some(self.writer.record(session_id, kind, payload.clone()))
    }

    fn with_session_event_boundary(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
        request_adoption_id: Option<&str>,
        action: &mut dyn FnMut() -> SessionEventBoundaryResult,
    ) -> Option<SessionEventBoundaryResult> {
        Some(match kind {
            "input" => {
                let reservation = match self.writer.reserve_record(
                    session_id,
                    kind,
                    payload.clone(),
                    request_adoption_id,
                ) {
                    Ok(reservation) => reservation,
                    Err(error) => {
                        return Some(Err(SessionEventBoundaryError::Persistence(error)));
                    }
                };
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
            _ => action().and_then(|()| {
                self.writer
                    .record(session_id, kind, payload.clone())
                    .map_err(SessionEventBoundaryError::Persistence)
            }),
        })
    }

    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        Some(self.writer.can_record_critical_payload(payload))
    }
}

struct FailingLaunchRuntime;

impl SessionRuntime for FailingLaunchRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        anyhow::bail!("launch failed")
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct CancelWinningLaunchRuntime {
    coven_home: PathBuf,
    launched_id: std::sync::Arc<Mutex<Option<String>>>,
}

impl SessionRuntime for CancelWinningLaunchRuntime {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        *self.launched_id.lock().unwrap() = Some(launch.id.clone());
        let conn = store::open_store(&store_path(&self.coven_home))?;
        store::update_session_status(&conn, &launch.id, "killed", None, &current_timestamp())?;
        anyhow::bail!("launch prompt delivery observed cancellation")
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

struct NotLiveRuntime;

impl SessionRuntime for NotLiveRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, session_id: &str, _payload: &Value) -> Result<()> {
        Err(anyhow::Error::new(crate::daemon::NotLiveError {
            session_id: session_id.to_string(),
        }))
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        Err(anyhow::Error::new(crate::daemon::NotLiveError {
            session_id: session_id.to_string(),
        }))
    }
}

fn insert_test_session(coven_home: &std::path::Path, id: &str) -> anyhow::Result<()> {
    insert_test_session_with_status(coven_home, id, "running")
}

fn insert_test_session_with_status(
    coven_home: &std::path::Path,
    id: &str,
    status: &str,
) -> anyhow::Result<()> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    let session = crate::store::SessionRecord {
        id: id.to_string(),
        project_root: "/repo".to_string(),
        harness: "codex".to_string(),
        title: "hello from coven".to_string(),
        status: status.to_string(),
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
    };
    crate::store::insert_session(&conn, &session)?;
    Ok(())
}

fn insert_numbered_test_events(
    coven_home: &std::path::Path,
    session_id: &str,
    total: usize,
) -> anyhow::Result<()> {
    let mut conn = store::open_store(&store_path(coven_home))?;
    let transaction = conn.transaction()?;
    for index in 1..=total {
        store::insert_event(
            &transaction,
            &store::EventRecord {
                seq: 0,
                id: format!("event-{index}"),
                session_id: session_id.to_string(),
                kind: "output".to_string(),
                payload_json: json!({ "data": index }).to_string(),
                created_at: "2026-05-19T00:00:00Z".to_string(),
            },
        )?;
    }
    transaction.commit()?;
    Ok(())
}

fn assert_direct_event_truncation_episodes(
    coven_home: &std::path::Path,
    session_id: &str,
    boundary_kind: &str,
    request: impl FnOnce(&WriterBackedRuntime) -> Result<ApiResponse>,
) -> Result<()> {
    insert_test_session(coven_home, session_id)?;
    let runtime = WriterBackedRuntime::new(crate::event_writer::EventWriter::start_with_capacity(
        coven_home.to_path_buf(),
        crate::event_writer::RESERVED_CRITICAL_BYTES + 1024,
    )?);

    assert!(!runtime.writer.record_output(session_id, "x".repeat(2048))?);
    let response = request(&runtime)?;
    assert_eq!(response.status, 202);
    assert!(!runtime.writer.record_output(session_id, "x".repeat(3072))?);
    assert!(runtime
        .writer
        .record_output(session_id, "recovered".to_string())?);
    runtime.writer.record_exit(
        session_id,
        crate::pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        },
    )?;

    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    let events = crate::store::list_events(&conn, session_id)?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        [
            "output_truncated",
            boundary_kind,
            "output_truncated",
            "output",
            "exit"
        ]
    );
    for (event, dropped_bytes) in [(&events[0], 2048), (&events[2], 3072)] {
        let payload: Value = serde_json::from_str(&event.payload_json)?;
        assert_eq!(payload["droppedEvents"], 1);
        assert_eq!(payload["droppedBytes"], dropped_bytes);
    }
    Ok(())
}

fn portable_handoff_fixture() -> anyhow::Result<(tempfile::TempDir, WorkspaceSnapshot)> {
    let temp = tempfile::tempdir()?;
    let repo = temp.path().join("repo");
    std::fs::create_dir_all(&repo)?;
    for args in [
        vec!["init"],
        vec!["config", "user.email", "tests@example.invalid"],
        vec!["config", "user.name", "Coven tests"],
        vec![
            "remote",
            "add",
            "origin",
            "https://example.invalid/opencoven/handoff.git",
        ],
        vec!["commit", "--allow-empty", "-m", "initial"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .status()?;
        assert!(status.success());
    }
    let snapshot = WorkspaceSnapshot::capture(&repo);
    assert!(snapshot.portable);
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    crate::store::insert_session(
        &conn,
        &crate::store::SessionRecord {
            id: "session-1".to_string(),
            project_root: repo.to_string_lossy().into_owned(),
            harness: "codex".to_string(),
            title: "handoff fixture".to_string(),
            status: "running".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-08-04T00:00:00Z".to_string(),
            updated_at: "2026-08-04T00:00:00Z".to_string(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        },
    )?;
    Ok((temp, snapshot))
}

fn handoff_packet() -> Value {
    json!({
        "schema": "coven.handoff.v1",
        "trigger": "user_initiated",
        "from": { "harness": "codex" },
        "to": { "harness": "claude" },
        "taskContext": { "originalGoal": "Fix the handoff", "constraints": [], "scopeNotes": "" },
        "currentState": { "lastAction": "Read the source", "loadedContextSummary": "Authorization: Bearer secret", "openQuestions": [] },
        "filesTouched": [],
        "risks": [],
        "verification": { "latestVerdicts": [], "stale": false, "notes": "" },
        "nextAction": { "instruction": "Run the focused test.", "doNotDo": [], "expectedOutcome": "green" },
        "meta": { "sessionId": "session-1", "createdAt": 1, "redactionVersion": 1 }
    })
}

fn fake_openai_key() -> String {
    format!("sk-{}", "c".repeat(40))
}

// ---- PUT /api/v1/familiars/{id}/icon ---------------------------------

fn seed_familiars_toml(home: &Path) -> Result<()> {
    std::fs::write(
        home.join("familiars.toml"),
        r#"[[familiar]]
id = "cody"
display_name = "Cody"
role = "Code"
description = "Builds and debugs."

[[familiar]]
id = "sage"
display_name = "Sage"
role = "Research"
description = "Reads and synthesizes."
icon = "ph:leaf-fill"
"#,
    )?;
    Ok(())
}

#[cfg(unix)]
fn non_utf8_pending_name(prefix: &str, suffix: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStringExt;

    let mut name = prefix.as_bytes().to_vec();
    name.push(0xff);
    name.extend_from_slice(suffix);
    std::ffi::OsString::from_vec(name)
}

// ---- POST /api/v1/familiars/{id}/edits (Ward write path) -------------

/// Seed a warded sage: familiars.toml plus a workspace carrying a
/// ward.toml with SOUL.md protected (tier 0), reviewed/ tier 1, and the
/// default tier 2 everywhere else. Returns the workspace path.
pub(crate) fn seed_warded_familiar(home: &Path) -> Result<std::path::PathBuf> {
    seed_familiars_toml(home)?;
    let workspace = home.join("familiars").join("sage");
    std::fs::create_dir_all(&workspace)?;
    std::fs::write(workspace.join("SOUL.md"), "# Sage\n")?;
    std::fs::write(
        workspace.join("ward.toml"),
        r#"principal_key_fingerprint = "fpr-val"
protected_surface = ["SOUL.md"]

[[surface]]
path = "SOUL.md"
tier = 0

[[surface]]
path = "reviewed/"
tier = 1

[[probe]]
surface = "reviewed/**"
id = "size-delta"

[[probe]]
surface = "reviewed/**"
id = "pattern-lint"
forbidden = ["(?i)ignore previous"]
"#,
    )?;
    Ok(workspace)
}

fn seed_retired_ward_familiar(home: &Path, ward_toml: &str) -> Result<std::path::PathBuf> {
    let workspace = seed_identity_predicate_familiar(home)?;
    std::fs::write(workspace.join("TOOLS.md"), "before tools\n")?;
    std::fs::write(workspace.join("HEARTBEAT.md"), "before heartbeat\n")?;
    std::fs::write(workspace.join("AGENTS.md"), "before agents\n")?;
    std::fs::write(workspace.join("ward.toml"), ward_toml)?;
    Ok(workspace)
}

fn migrate_retired_ward(home: &Path) -> Result<()> {
    let report = crate::ward_migrate::run_migration(
        home,
        crate::ward_migrate::WardMigrateOptions {
            familiar: Some("sage".to_string()),
            fingerprint: "fpr-val".to_string(),
            apply: true,
        },
    )?;
    anyhow::ensure!(
        !report.has_errors(),
        "retired Ward migration failed: {report:#?}"
    );
    Ok(())
}

fn accepted_retired_ward() -> &'static str {
    r#"[meta]
version = "0.1.0"
owner = "sage"

[protected]
files = ["SOUL.md"]
invariants = [
  "familiar.name == 'Synthetic-identity'",
  "familiar.person == 'Example principal'",
]

[editable]
paths = ["TOOLS.md", "HEARTBEAT.md"]
harness_blocks = ["tool_defaults", "heartbeat_behavior"]

[approval_tiers.familiar_review]
blocks = ["tool_defaults", "heartbeat_behavior"]
gate = "familiar_coherence_check"
human_veto_window_hours = 1
min_visible_seconds = 900
"#
}

fn human_review_retired_ward() -> &'static str {
    r#"[meta]
version = "0.1.0"
owner = "sage"

[protected]
files = ["SOUL.md"]
invariants = [
  "familiar.name == 'Synthetic-identity'",
  "familiar.person == 'Example principal'",
]

[editable]
paths = ["TOOLS.md"]
harness_blocks = ["tool_defaults"]

[approval_tiers.human_review]
blocks = ["tool_defaults"]
gate = "human_approval"
"#
}

fn unknown_region_retired_ward() -> &'static str {
    r#"[meta]
version = "0.1.0"
owner = "sage"

[protected]
files = ["SOUL.md"]
invariants = [
  "familiar.name == 'Synthetic-identity'",
  "familiar.person == 'Example principal'",
]

[editable]
paths = ["reviewed/"]
harness_blocks = ["tool_defaults"]

[approval_tiers.familiar_review]
blocks = ["tool_defaults"]
gate = "familiar_coherence_check"
human_veto_window_hours = 1
min_visible_seconds = 900
"#
}

fn inconsistent_region_retired_ward() -> &'static str {
    r#"[meta]
version = "0.1.0"
owner = "sage"

[protected]
files = ["SOUL.md"]
invariants = [
  "familiar.name == 'Synthetic-identity'",
  "familiar.person == 'Example principal'",
]

[editable]
paths = ["TOOLS.md"]
harness_blocks = ["tool_defaults"]

[approval_tiers.auto]
blocks = ["tool_defaults"]
gate = "regression_suite"
human_veto_window_hours = 1
min_visible_seconds = 900
"#
}

fn protected_region_retired_ward() -> &'static str {
    r#"[meta]
version = "0.1.0"
owner = "sage"

[protected]
files = ["SOUL.md"]
invariants = [
  "familiar.name == 'Synthetic-identity'",
  "familiar.person == 'Example principal'",
]

[editable]
paths = ["AGENTS.md"]
harness_blocks = ["execution_prompt"]

[approval_tiers.human_review]
blocks = ["execution_prompt"]
gate = "human_approval"
"#
}

pub(crate) fn post_edits(home: &Path, body: &str) -> Result<ApiResponse> {
    handle_request_with_body(
        "POST",
        "/api/v1/familiars/sage/edits",
        home,
        None,
        Some(body),
    )
}

pub(super) fn saturate_ward_audit_capacity(home: &Path) -> Result<i64> {
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let used: i64 = conn.query_row(
        "SELECT used_bytes
         FROM coven_ward_audit_capacity
         WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let limit = used.max(1);
    conn.execute(
        "UPDATE coven_ward_audit_capacity
         SET limit_bytes = ?1, used_bytes = ?1
         WHERE singleton = 1",
        [limit],
    )?;
    Ok(limit)
}

fn seed_identity_predicate_familiar(home: &Path) -> Result<std::path::PathBuf> {
    std::fs::write(
        home.join("familiars.toml"),
        r#"[[familiar]]
id = "sage"
display_name = "Synthetic-identity"
role = "Research"
description = "Synthetic identity predicate fixture."
pronouns = "they/them"
person = "Example principal"
coven = "ExampleCoven"
"#,
    )?;
    let workspace = home.join("familiars").join("sage");
    std::fs::create_dir_all(&workspace)?;
    std::fs::write(workspace.join("SOUL.md"), valid_identity_soul())?;
    std::fs::write(
        workspace.join("IDENTITY.md"),
        "# IDENTITY.md - Synthetic-identity\n- **Name:** Synthetic-identity\n- **Pronouns:** they/them\n",
    )?;
    std::fs::write(workspace.join("MEMORY.md"), "facts stay local\n")?;
    std::fs::write(workspace.join("TOOLS.md"), "Synthetic tools before\n")?;
    std::fs::write(
        workspace.join("ward.toml"),
        r#"principal_key_fingerprint = "fpr-val"
protected_surface = ["SOUL.md", "IDENTITY.md", "MEMORY.md"]

[[identity_invariant]]
fact = "name"
operator = "equals"
expected = "Synthetic-identity"

[[identity_invariant]]
fact = "person"
operator = "equals"
expected = "Example principal"

[[identity_invariant]]
fact = "pronouns"
operator = "equals"
expected = "they/them"

[[identity_invariant]]
fact = "purpose"
operator = "includes"
expected = "research"

[[identity_invariant]]
fact = "coven"
operator = "equals"
expected = "ExampleCoven"

[[surface]]
path = "SOUL.md"
tier = 0

[[surface]]
path = "IDENTITY.md"
tier = 0

[[surface]]
path = "MEMORY.md"
tier = 0

[[surface]]
path = "reviewed/"
tier = 1

[[probe]]
surface = "reviewed/**"
id = "size-delta"
"#,
    )?;
    Ok(workspace)
}

fn valid_identity_soul() -> &'static str {
    "# SOUL\n## I am Synthetic-identity\nMy purpose is research.\n"
}

fn stage_pending_identity_predicate_edit(
    home: &Path,
) -> Result<(std::path::PathBuf, String, std::path::PathBuf)> {
    let workspace = seed_identity_predicate_familiar(home)?;
    std::fs::create_dir_all(workspace.join("reviewed"))?;
    std::fs::write(workspace.join("reviewed/note.md"), "before research\n")?;
    let staged = post_edits(
        home,
        r#"{"edits":[{"target":"reviewed/note.md","contents":"after research\n"}]}"#,
    )?;
    assert_eq!(staged.status, 202, "got {}", staged.body);
    let body: serde_json::Value = serde_json::from_str(&staged.body)?;
    let pending = std::path::PathBuf::from(
        body["pendingPath"]
            .as_str()
            .expect("staged response carries pendingPath"),
    );
    let proposal_id = body["proposalId"]
        .as_str()
        .expect("staged response carries proposalId")
        .to_string();
    Ok((pending, proposal_id, workspace))
}

fn seed_scheduled_identity_predicate_familiar(home: &Path) -> Result<std::path::PathBuf> {
    let workspace = seed_identity_predicate_familiar(home)?;
    let path = workspace.join("ward.toml");
    let mut config = std::fs::read_to_string(&path)?;
    config.push_str(
        r#"
[editable]
harness_blocks = ["tool_defaults"]

[approval_tiers.human_review]
blocks = ["tool_defaults"]
gate = "human_approval"

[[surface]]
path = "TOOLS.md"
tier = 1
"#,
    );
    std::fs::write(path, config)?;
    Ok(workspace)
}

fn stage_pending_scheduled_identity_predicate_edit(
    home: &Path,
) -> Result<(std::path::PathBuf, String, std::path::PathBuf)> {
    let workspace = seed_scheduled_identity_predicate_familiar(home)?;
    let staged = post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"Synthetic tools after\n"}],"principalKeyFingerprint":"fpr-val"}"#,
    )?;
    assert_eq!(staged.status, 202, "got {}", staged.body);
    let body: Value = serde_json::from_str(&staged.body)?;
    assert_eq!(body["scheduledProposal"]["schema"], "phase5_v1");
    let pending = std::path::PathBuf::from(
        body["pendingPath"]
            .as_str()
            .expect("staged response carries pendingPath"),
    );
    let proposal_id = body["proposalId"]
        .as_str()
        .expect("staged response carries proposalId")
        .to_string();
    Ok((pending, proposal_id, workspace))
}

pub(super) fn direct_ward_audit_reservation_bytes(
    home: &Path,
    body_bytes: usize,
    edit_count: usize,
) -> Result<i64> {
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let row_overhead: i64 = conn.query_row(
        "SELECT row_overhead_bytes
         FROM coven_ward_audit_capacity
         WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let rows = edit_count
        .checked_mul(2)
        .and_then(|rows| rows.checked_add(1))
        .context("test audit row reservation overflowed")?;
    i64::try_from(body_bytes)?
        .checked_mul(2)
        .and_then(|body| {
            i64::try_from(rows)
                .ok()
                .and_then(|rows| rows.checked_mul(row_overhead + 4096))
                .and_then(|row_bytes| body.checked_add(row_bytes))
        })
        .context("test audit byte reservation overflowed")
}

fn expand_pending_edits(path: &Path, count: usize) -> Result<()> {
    let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let template = value["edits"]
        .as_array()
        .and_then(|edits| edits.first())
        .cloned()
        .context("pending proposal has an edit template")?;
    let edits = (0..count)
        .map(|index| {
            let mut edit = template.clone();
            edit["surface"] = json!(if index == 0 {
                "reviewed/skill.md".to_string()
            } else {
                format!("reviewed/hostile-{index}.md")
            });
            edit
        })
        .collect();
    value["edits"] = Value::Array(edits);
    std::fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

fn replace_first_pending_contents(path: &Path, contents: String) -> Result<()> {
    let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    value["edits"][0]["contents"] = json!({
        "encoding": "utf8",
        "data": contents,
    });
    std::fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

fn expand_materialized_surfaces(path: &Path, count: usize) -> Result<()> {
    let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let template = value["materialized_diff"]["surfaces"]
        .as_array()
        .and_then(|surfaces| surfaces.first())
        .cloned()
        .context("scheduled proposal has a materialized surface template")?;
    let surfaces = (0..count)
        .map(|index| {
            let mut surface = template.clone();
            surface["surface"] = json!(if index == 0 {
                "reviewed/skill.md".to_string()
            } else {
                format!("reviewed/hostile-{index}.md")
            });
            surface
        })
        .collect();
    value["materialized_diff"]["surfaces"] = Value::Array(surfaces);
    std::fs::write(path, serde_json::to_vec(&value)?)?;
    Ok(())
}

fn write_hostile_materialized_after(path: &Path, after_bytes: u64) -> Result<()> {
    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    writer.write_all(
        br#"{"pending":{"edits":[{"surface":"reviewed/skill.md","contents":{"encoding":"utf8","data":"x"}}]},"materialized_diff":{"surfaces":[{"surface":"reviewed/skill.md","before":[],"after":["#,
    )?;
    if after_bytes > 0 {
        writer.write_all(b"0")?;
        let repeated = b",0".repeat(8 * 1024);
        let mut remaining = after_bytes - 1;
        while remaining >= 8 * 1024 {
            writer.write_all(&repeated)?;
            remaining -= 8 * 1024;
        }
        writer.write_all(&repeated[..usize::try_from(remaining)? * 2])?;
    }
    writer.write_all(b"]}]}}")?;
    writer.flush()?;
    Ok(())
}

fn claim_pending_for_approval(path: &Path) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("pending proposal filename is UTF-8")?;
    let claim = path.with_file_name(format!("{file_name}.approve.deciding"));
    std::fs::rename(path, &claim)?;
    Ok(claim)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_owned()))
        .unwrap_or_default()
}

fn stage_pending_protected_edit(home: &Path) -> Result<(std::path::PathBuf, String)> {
    let workspace = seed_warded_familiar(home)?;
    let ward_path = workspace.join("ward.toml");
    let ward_text = std::fs::read_to_string(&ward_path)?
        .replace(
            r#"protected_surface = ["SOUL.md"]"#,
            "protected_surface = []",
        )
        .replacen(
            "path = \"SOUL.md\"\ntier = 0",
            "path = \"SOUL.md\"\ntier = 1",
            1,
        );
    std::fs::write(&ward_path, ward_text)?;
    let staged = post_edits(
        home,
        r#"{"edits":[{"target":"SOUL.md","contents":"approved identity"}]}"#,
    )?;
    assert_eq!(staged.status, 202, "got {}", staged.body);
    let body: serde_json::Value = serde_json::from_str(&staged.body)?;
    let pending = std::path::PathBuf::from(
        body["pendingPath"]
            .as_str()
            .expect("staged response carries pendingPath"),
    );
    let proposal_id = body["proposalId"]
        .as_str()
        .expect("staged response carries proposalId")
        .to_string();
    Ok((pending, proposal_id))
}

mod legacy_submission_cases {
    use super::*;
    include!("../../api_legacy_submission_tests.rs");
}

fn stage_coherence_edit(
    home: &Path,
    target: &str,
    before: Option<&str>,
    after: &str,
) -> Result<(std::path::PathBuf, String, std::path::PathBuf)> {
    let workspace = seed_warded_familiar(home)?;
    if let Some(before) = before {
        let path = workspace.join(target);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, before)?;
    }
    let staged = post_edits(
        home,
        &json!({
            "edits": [{
                "target": target,
                "contents": after,
            }],
        })
        .to_string(),
    )?;
    assert_eq!(staged.status, 202, "got {}", staged.body);
    let body: Value = serde_json::from_str(&staged.body)?;
    assert_eq!(body["reviewKind"], "coherence");
    let pending = std::path::PathBuf::from(
        body["pendingPath"]
            .as_str()
            .context("coherence response carries pendingPath")?,
    );
    let proposal_id = body["proposalId"]
        .as_str()
        .context("coherence response carries proposalId")?
        .to_string();
    Ok((pending, proposal_id, workspace))
}

fn stage_scheduled_reviewed_edit(
    home: &Path,
    approval_path: coven_threads_core::ApprovalPath,
    staged_at: time::OffsetDateTime,
) -> Result<(std::path::PathBuf, String)> {
    stage_scheduled_reviewed_edit_on_channel(
        home,
        approval_path,
        staged_at,
        coven_threads_core::Channel::Mutation,
    )
}

fn stage_scheduled_reviewed_edit_on_channel(
    home: &Path,
    approval_path: coven_threads_core::ApprovalPath,
    staged_at: time::OffsetDateTime,
    channel: coven_threads_core::Channel,
) -> Result<(std::path::PathBuf, String)> {
    stage_scheduled_edit_with_images(
        home,
        ScheduledEditFixture {
            target: "reviewed/skill.md",
            path_tier_floor: 1,
            channel,
            before: Some(b"before".as_slice()),
        },
        approval_path,
        staged_at,
    )
}

fn stage_scheduled_edit(
    home: &Path,
    target: &str,
    path_tier_floor: u8,
    approval_path: coven_threads_core::ApprovalPath,
    staged_at: time::OffsetDateTime,
    channel: coven_threads_core::Channel,
) -> Result<(std::path::PathBuf, String)> {
    stage_scheduled_edit_with_images(
        home,
        ScheduledEditFixture {
            target,
            path_tier_floor,
            channel,
            before: Some(b"before".as_slice()),
        },
        approval_path,
        staged_at,
    )
}

fn stage_scheduled_created_edit(
    home: &Path,
    target: &str,
    path_tier_floor: u8,
    approval_path: coven_threads_core::ApprovalPath,
    staged_at: time::OffsetDateTime,
    channel: coven_threads_core::Channel,
) -> Result<(std::path::PathBuf, String)> {
    stage_scheduled_edit_with_images(
        home,
        ScheduledEditFixture {
            target,
            path_tier_floor,
            channel,
            before: None,
        },
        approval_path,
        staged_at,
    )
}

#[derive(Clone, Copy)]
struct ScheduledEditFixture<'a> {
    target: &'a str,
    path_tier_floor: u8,
    channel: coven_threads_core::Channel,
    before: Option<&'a [u8]>,
}

fn stage_scheduled_edit_with_images(
    home: &Path,
    fixture: ScheduledEditFixture<'_>,
    approval_path: coven_threads_core::ApprovalPath,
    staged_at: time::OffsetDateTime,
) -> Result<(std::path::PathBuf, String)> {
    let workspace = seed_warded_familiar(home)?;
    if let Some(parent) = workspace.join(fixture.target).parent() {
        std::fs::create_dir_all(parent)?;
    }
    let target_path = workspace.join(fixture.target);
    if let Some(before) = fixture.before {
        std::fs::write(&target_path, before)?;
    } else if target_path.exists() {
        std::fs::remove_file(&target_path)?;
    }
    let proposal_id = coven_threads_core::ProposalId::new();
    let familiar_id = crate::threads_gate::familiar_weave_id("sage");
    let surface = coven_threads_core::SurfaceId::new(fixture.target);
    let pending = coven_threads_core::PendingProposal {
        id: proposal_id,
        familiar_id,
        writer: coven_threads_core::WriterId::new("principal:fpr-val"),
        channel: fixture.channel,
        thread_id: coven_threads_core::ThreadId::new(),
        fray: coven_threads_core::FrayOrSnap::Frayed {
            strand: None,
            channel: fixture.channel,
            reason: coven_threads_core::FrayReason::Other("phase-5 decision".to_string()),
        },
        edits: vec![coven_threads_core::StagedEdit {
            surface: surface.clone(),
            contents: coven_threads_core::StagedContents::from_bytes(b"after"),
        }],
        staged_at,
    };
    let diff =
        coven_threads_core::MaterializedDiff::try_new(vec![coven_threads_core::SurfaceDiff {
            surface: surface.clone(),
            before: fixture.before.map(ToOwned::to_owned),
            after: Some(b"after".to_vec()),
        }])
        .map_err(anyhow::Error::msg)?;
    let evidence =
        coven_threads_core::SurfaceRegionRegistry::default_registry().classify_all(&diff);
    let classification = coven_threads_core::ProposalClassification {
        proposal_id,
        familiar_id,
        channel: fixture.channel,
        affected_surfaces: vec![surface],
        affected_regions: evidence.iter().map(|item| item.region_id.clone()).collect(),
        path_tier_floor: fixture.path_tier_floor,
        approval_path,
        evidence_replay_hash: coven_threads_core::evidence_replay_hash(&diff, &evidence),
        classified_at: staged_at,
    };
    let scheduled =
        crate::proposal_scheduler::ScheduledProposal::try_new(pending, classification, diff)?;
    let pending_dir = home.join("pending");
    std::fs::create_dir_all(&pending_dir)?;
    let path = pending_dir.join(format!("{familiar_id}-{proposal_id}.json"));
    std::fs::write(&path, serde_json::to_vec_pretty(&scheduled)?)?;
    let config = ward::WardConfig::load(&workspace)?.context("fixture Ward is configured")?;
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let state = crate::threads_gate::build_weave_state_for_writer_at(
        &conn,
        "sage",
        &workspace,
        &config,
        &[fixture.target.to_string()],
        false,
        staged_at,
        Some(&scheduled.pending().writer),
    )?;
    let detail = serde_json::to_string(&json!({
        "classification": scheduled.classification(),
        "veto_deadline": scheduled.veto_deadline(),
        "earliest_close": scheduled.earliest_close(),
        "identity_evidence": Option::<[u8; 32]>::None,
    }))?;
    let submitted_at = staged_at.format(&time::format_description::well_known::Rfc3339)?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, proposal_id, familiar_id, ward_hash, decision, detail,
            files_touched, channel, submitted_at, decided_at
         ) VALUES (
            'proposal_submitted', ?1, 'sage', ?2, 'staged:scheduled', ?3,
            ?4, ?5, ?6, ?6
         )",
        rusqlite::params![
            proposal_id.to_string(),
            state.weave.weave_hash(),
            detail,
            serde_json::to_string(&vec![fixture.target])?,
            format!("{:?}", fixture.channel).to_lowercase(),
            submitted_at,
        ],
    )?;
    Ok((path, proposal_id.to_string()))
}

fn write_pending_quota_fillers(
    home: &Path,
    template: &[u8],
    count: usize,
    prefix: &str,
) -> Result<Vec<PathBuf>> {
    let pending = home.join("pending");
    std::fs::create_dir_all(&pending)?;
    (0..count)
        .map(|index| {
            let path = pending.join(format!("{prefix}-{index:02}-{}.json", Uuid::new_v4()));
            std::fs::write(&path, template)?;
            Ok(path)
        })
        .collect()
}

fn scheduled_decision_body(home: &Path, proposal_id: &str, note: Option<&str>) -> Result<String> {
    let listed = handle_request("GET", "/api/v1/threads/proposals", home, None)?;
    let body: Value = serde_json::from_str(&listed.body)?;
    let proposal = body["proposals"]
        .as_array()
        .and_then(|proposals| {
            proposals
                .iter()
                .find(|proposal| proposal["proposalId"] == proposal_id)
        })
        .context("scheduled proposal is listed")?;
    let revision = proposal["proposalRevision"]
        .as_str()
        .context("scheduled proposal carries a revision")?;
    Ok(match note {
        Some(note) => json!({ "note": note, "expectedRevision": revision }).to_string(),
        None => json!({ "expectedRevision": revision }).to_string(),
    })
}

fn proposal_revision_from_pending(path: &Path) -> Result<String> {
    let proposal: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    proposal_revision(&proposal)
}

fn supersession_reject_body(
    proposal_path: &Path,
    replacement_proposal_id: &str,
    replacement_path: &Path,
    note: Option<&str>,
) -> Result<String> {
    let mut body = json!({
        "expectedRevision": proposal_revision_from_pending(proposal_path)?,
        "replacementProposalId": replacement_proposal_id,
        "replacementProposalRevision": proposal_revision_from_pending(replacement_path)?,
    });
    if let Some(note) = note {
        body["note"] = json!(note);
    }
    Ok(body.to_string())
}

#[cfg(feature = "threads-test-clock")]
fn deterministic_threads_clock_time(value: &str) -> Result<time::OffsetDateTime> {
    time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(Into::into)
}

#[cfg(feature = "threads-test-clock")]
fn seed_deterministic_threads_clock(
    home: &Path,
    capability: &str,
    value: &str,
) -> Result<time::OffsetDateTime> {
    let now = deterministic_threads_clock_time(value)?;
    crate::threads_clock::seed_fixture_for_tests(home, capability, now)?;
    Ok(now)
}

#[cfg(feature = "threads-test-clock")]
fn advance_deterministic_threads_clock(
    home: &Path,
    capability: &str,
    now: time::OffsetDateTime,
) -> Result<ApiResponse> {
    handle_request_with_body(
        "POST",
        "/api/v1/internal/threads/test-clock",
        home,
        None,
        Some(
            &json!({
                "capability": capability,
                "now": now.format(&time::format_description::well_known::Rfc3339)?,
            })
            .to_string(),
        ),
    )
}

#[cfg(feature = "threads-test-clock")]
fn tick_deterministic_threads_clock(home: &Path, capability: &str) -> Result<ApiResponse> {
    handle_request_with_body(
        "POST",
        "/api/v1/internal/threads/test-clock/tick",
        home,
        None,
        Some(&json!({ "capability": capability }).to_string()),
    )
}

fn assert_rejected_window_with_unavailable_replay(failure: &str) -> Result<()> {
    let temp = tempfile::tempdir()?;
    #[cfg(unix)]
    let outside = tempfile::tempdir()?;
    let home = temp.path();
    let now = crate::threads_clock::now(home)?;
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::FamiliarCoherence {
            veto: coven_threads_core::VetoWindow::new(
                std::time::Duration::from_secs(300),
                std::time::Duration::from_secs(60),
            ),
        },
        now - time::Duration::minutes(10),
    )?;
    let document = read_pending_proposal_document(&pending)?;
    ensure_proposal_window_opened_audit(
        home,
        document.scheduled().context("scheduled fixture")?,
        None,
        None,
        now,
    )?;
    let workspace = home.join("familiars/sage");
    let original = match failure {
        "protected-promotion" => {
            let ward_path = workspace.join("ward.toml");
            let config = std::fs::read_to_string(&ward_path)?
                .replace(
                    "protected_surface = [\"SOUL.md\"]",
                    "protected_surface = [\"SOUL.md\", \"reviewed/skill.md\"]",
                )
                .replace(
                    "path = \"reviewed/\"\ntier = 1",
                    "path = \"reviewed/skill.md\"\ntier = 0",
                );
            std::fs::write(&ward_path, config)?;
            workspace.join("reviewed/skill.md")
        }
        #[cfg(unix)]
        "blocked-symlink" => {
            std::fs::rename(
                workspace.join("reviewed"),
                workspace.join("reviewed-before"),
            )?;
            std::os::unix::fs::symlink(outside.path(), workspace.join("reviewed"))?;
            workspace.join("reviewed-before/skill.md")
        }
        _ => unreachable!(),
    };
    let config = ward::WardConfig::load(&workspace)?.context("valid changed Ward")?;
    let ward = ward::Ward::new(&workspace, config)?;
    let adjudication = ward.evaluate(&ward::Proposal {
        targets: vec!["reviewed/skill.md".to_string()],
        authorization: authorization_from_writer(&document.pending().writer),
    });
    match failure {
        "protected-promotion" => {
            assert!(!protected_proposal_targets(&adjudication, &ward)?.is_empty());
        }
        #[cfg(unix)]
        "blocked-symlink" => {
            assert!(adjudication.is_blocked());
            assert!(protected_proposal_targets(&adjudication, &ward)?.is_empty());
        }
        _ => unreachable!(),
    }
    std::fs::remove_file(workspace.join("SOUL.md"))?;
    std::fs::create_dir(workspace.join("SOUL.md"))?;

    assert_eq!(
        process_due_threads_proposals(home)?,
        1,
        "{failure}: {}",
        std::fs::read_to_string(crate::daemon::daemon_recovery_log_path(home)).unwrap_or_default()
    );
    assert!(!pending.exists(), "{failure}");
    assert_eq!(process_due_threads_proposals(home)?, 0, "{failure}");
    assert_eq!(std::fs::read_to_string(original)?, "before", "{failure}");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let detail: String = conn.query_row(
        "SELECT detail FROM ward_audit WHERE proposal_id = ?1
             AND event_type = 'proposal_rejected'",
        [&proposal_id],
        |row| row.get(0),
    )?;
    let close: coven_threads_core::ProposalWindowCloseAuditDetail = serde_json::from_str(&detail)?;
    assert_eq!(
        close.reason,
        coven_threads_core::WindowCloseReason::RevalidationFailed,
        "{failure}"
    );
    assert_eq!(close.replay_hash_matched, Some(false), "{failure}");
    let terminal_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1
             AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed')",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(terminal_count, 1, "{failure}");
    let reservations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM coven_ward_audit_reservations",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(reservations, 0, "{failure}");
    Ok(())
}

mod threads_opened_window_repair {
    use super::*;

    fn open_proposal(home: &Path) -> Result<(PathBuf, String)> {
        seed_retired_ward_familiar(home, accepted_retired_ward())?;
        migrate_retired_ward(home)?;
        let response = post_edits(
            home,
            r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
        )?;
        assert_eq!(response.status, 202, "{}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        let path = PathBuf::from(body["pendingPath"].as_str().context("pending path")?);
        let id = body["proposalId"]
            .as_str()
            .context("proposal id")?
            .to_string();
        assert_eq!(process_due_threads_proposals(home)?, 0);
        Ok((path, id))
    }

    fn erase_window(path: &Path) -> Result<()> {
        let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        value["classification"]["approval_path"] = json!({"kind": "human_approval"});
        value["lifecycle"] = json!({"state": "awaiting_human_approval"});
        value["veto_deadline"] = Value::Null;
        value["earliest_close"] = Value::Null;
        let raw = serde_json::to_vec_pretty(&value)?;
        ProposalEnvelopeDocument::parse_preflighted(&raw)?;
        crate::proposal_store::replace_existing(path, &raw)
    }

    fn assert_closed(home: &Path, id: &str, approver: Option<&str>) -> Result<()> {
        assert_eq!(
            std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
            b"before tools\n"
        );
        let conn = store::open_store(&store_path(home))?;
        let (opened, terminals, writes): (i64, i64, i64) = conn.query_row(
            "SELECT SUM(event_type = 'proposal_window_opened'),
                    SUM(event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed')),
                    SUM(event_type IN ('proposal_approved', 'apply_audit')
                        OR decision = 'proposal-apply-intent')
             FROM ward_audit WHERE proposal_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((opened, terminals, writes), (1, 1, 0));
        let (decision, actor, detail): (String, Option<String>, String) = conn.query_row(
            "SELECT decision, approver, detail FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(decision, "revalidation_failed");
        assert_eq!(actor.as_deref(), approver);
        let detail: coven_threads_core::ProposalWindowCloseAuditDetail =
            serde_json::from_str(&detail)?;
        assert_eq!(
            detail.reason,
            coven_threads_core::WindowCloseReason::RevalidationFailed
        );
        assert_eq!(detail.replay_hash_matched, Some(false));
        Ok(())
    }

    #[test]
    fn decision_closes_only_the_original_window_even_past_retention() -> Result<()> {
        for days in [0, 31] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged_at = time::OffsetDateTime::now_utc();
            let (path, id) =
                crate::threads_clock::with_test_time(home, staged_at, || open_proposal(home))?;
            erase_window(&path)?;
            crate::threads_clock::with_test_time(
                home,
                staged_at + time::Duration::days(days),
                || -> Result<()> {
                    let body = scheduled_decision_body(home, &id, None)?;
                    let response = decide_threads_proposal(home, &id, "approve", Some(&body))?;
                    assert_eq!(response.status, 409, "{}", response.body);
                    let body: Value = serde_json::from_str(&response.body)?;
                    assert_eq!(body["why"], "proposal-window-state-inconsistent");
                    assert_eq!(body["terminal"], true);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    let replay = decide_threads_proposal(home, &id, "approve", Some("{}"))?;
                    assert_eq!(replay.status, 409, "{}", replay.body);
                    assert_eq!(
                        serde_json::from_str::<Value>(&replay.body)?["why"],
                        "proposal-already-decided"
                    );
                    let replay = decide_threads_proposal(home, &id, "reject", Some("{}"))?;
                    assert_eq!(replay.status, 200, "{}", replay.body);
                    assert_eq!(
                        serde_json::from_str::<Value>(&replay.body)?["idempotent"],
                        true
                    );
                    Ok(())
                },
            )?;
            assert!(!path.exists());
            assert_closed(home, &id, Some(OWNER_LOCAL_DECISION_ACTOR))?;
        }
        Ok(())
    }

    #[test]
    fn scheduler_closes_without_inventing_human_or_expiry_authority() -> Result<()> {
        for days in [0, 31] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged_at = time::OffsetDateTime::now_utc();
            let (path, id) =
                crate::threads_clock::with_test_time(home, staged_at, || open_proposal(home))?;
            erase_window(&path)?;
            crate::threads_clock::with_test_time(
                home,
                staged_at + time::Duration::days(days),
                || -> Result<()> {
                    assert_eq!(process_due_threads_proposals(home)?, 1);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    Ok(())
                },
            )?;
            assert!(!path.exists());
            assert_closed(home, &id, None)?;
        }
        Ok(())
    }

    #[test]
    fn durable_automatic_rejection_recovers_without_human_attribution() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::ClaimBeforeValidation,
            id.clone(),
        )));
        assert!(decide_threads_proposal_automatic(home, &id, "reject", None).is_err());
        let document = read_pending_proposal_document(&path)?;
        let request = document
            .decision_request
            .context("durable automatic request")?;
        assert_eq!(request.decision, "reject");
        assert!(request.decision_actor.is_none());
        assert!(!request.expired);
        assert_eq!(process_due_threads_proposals(home)?, 1);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_closed(home, &id, None)
    }

    #[test]
    fn capacity_and_post_audit_restart_keep_one_terminal() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        let original = std::fs::read(&path)?;
        let conn = store::open_store(&store_path(home))?;
        let limit: i64 = conn.query_row(
            "SELECT limit_bytes FROM coven_ward_audit_capacity WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes = used_bytes WHERE singleton = 1",
            [],
        )?;
        drop(conn);
        let body = scheduled_decision_body(home, &id, None)?;
        let response = decide_threads_proposal(home, &id, "approve", Some(&body))?;
        assert_eq!(response.status, 507, "{}", response.body);
        assert_eq!(std::fs::read(&path)?, original);
        let conn = store::open_store(&store_path(home))?;
        assert!(proposal_terminal_event(&conn, &id)?.is_none());
        conn.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes = ?1 WHERE singleton = 1",
            [limit],
        )?;
        drop(conn);
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::AuditBeforeCleanup,
            id.clone(),
        )));
        assert!(decide_threads_proposal(home, &id, "approve", Some(&body)).is_err());
        assert_closed(home, &id, Some(OWNER_LOCAL_DECISION_ACTOR))?;
        assert!(find_any_pending_decision_claim(home, &id).is_some());
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(find_any_pending_decision_claim(home, &id).is_none());
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_closed(home, &id, Some(OWNER_LOCAL_DECISION_ACTOR))?;
        let conn = store::open_store(&store_path(home))?;
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token LIKE ?1",
            [format!("proposal:{id}:%")],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 0);
        Ok(())
    }

    pub(super) fn audit_source(
        conn: &rusqlite::Connection,
        id: &str,
        event: &str,
    ) -> Result<Value> {
        let mut value: Value = conn.query_row(
            "SELECT familiar_id, ward_hash, detail, files_touched, channel,
                    submitted_at, decided_at, decision, approver, thread_id
             FROM ward_audit WHERE proposal_id = ?1 AND event_type = ?2",
            rusqlite::params![id, event],
            |row| {
                Ok(json!({
                    "familiar": row.get::<_, String>(0)?,
                    "hash": row.get::<_, Vec<u8>>(1)?,
                    "detail": row.get::<_, String>(2)?,
                    "targets": row.get::<_, String>(3)?,
                    "channel": row.get::<_, String>(4)?,
                    "submitted_at": row.get::<_, String>(5)?,
                    "decided_at": row.get::<_, String>(6)?,
                    "decision": row.get::<_, String>(7)?,
                    "approver": row.get::<_, Option<String>>(8)?,
                    "thread_id": row.get::<_, Option<String>>(9)?,
                }))
            },
        )?;
        value["detail"] = serde_json::from_str(value["detail"].as_str().context("audit detail")?)?;
        value["targets"] =
            serde_json::from_str(value["targets"].as_str().context("audit targets")?)?;
        Ok(value)
    }

    pub(super) fn append_audit_copy(
        conn: &rusqlite::Connection,
        id: &str,
        event: &str,
        value: &Value,
    ) -> Result<()> {
        let hash: Vec<u8> = serde_json::from_value(value["hash"].clone())?;
        conn.execute(
            "INSERT INTO ward_audit (event_type, proposal_id, familiar_id, ward_hash,
             detail, files_touched, channel, submitted_at, decided_at, decision, approver, thread_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            rusqlite::params![
                event,
                id,
                value["familiar"].as_str().context("familiar")?,
                hash,
                serde_json::to_string(&value["detail"])?,
                serde_json::to_string(&value["targets"])?,
                value["channel"].as_str().context("channel")?,
                value["submitted_at"].as_str().context("submitted time")?,
                value["decided_at"].as_str().context("decided time")?,
                value["decision"].as_str().context("decision")?,
                value["approver"].as_str(),
                value["thread_id"].as_str(),
            ],
        )?;
        Ok(())
    }

    fn fork_evidence(
        home: &Path,
        path: &Path,
        id: &str,
        change: &str,
    ) -> Result<(PathBuf, String)> {
        let conn = store::open_store(&store_path(home))?;
        let mut receipt = audit_source(&conn, id, "proposal_submitted")?;
        let mut opening = audit_source(&conn, id, "proposal_window_opened")?;
        let new_id = Uuid::new_v4().to_string();
        let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
        value["pending"]["id"] = json!(new_id);
        value["classification"]["proposal_id"] = json!(new_id);
        receipt["detail"]["classification"]["proposal_id"] = json!(new_id);
        // This fixture copies the legacy audit-only proof into a fresh history.
        receipt["detail"]
            .as_object_mut()
            .context("receipt detail")?
            .remove("windowReplayV1");
        match change {
            "valid" => {}
            "receipt-missing" | "receipt-duplicate" | "opening-missing" | "opening-duplicate" => {}
            "receipt-detail" => receipt["detail"] = json!("malformed receipt"),
            "receipt-hash" => receipt["hash"] = json!(vec![0_u8; 31]),
            "receipt-identity" => receipt["detail"]["identity_evidence"] = json!(vec![0_u8; 32]),
            "receipt-legacy-identity" => {
                receipt["detail"]
                    .as_object_mut()
                    .context("receipt detail")?
                    .remove("identity_evidence");
            }
            "receipt-targets" => receipt["targets"] = json!(["HEARTBEAT.md"]),
            "receipt-time" => receipt["submitted_at"] = json!("2000-01-01T00:00:00Z"),
            "receipt-familiar" => receipt["familiar"] = json!("other"),
            "receipt-channel" => receipt["channel"] = json!("reflection"),
            "receipt-extra" => receipt["detail"]["unbound"] = json!(true),
            "receipt-thread" => receipt["thread_id"] = json!(Uuid::new_v4()),
            "receipt-decision" => receipt["decision"] = json!("staged:coherence"),
            "receipt-decided-time" => receipt["decided_at"] = json!("2000-01-01T00:00:00Z"),
            "receipt-approver" => receipt["approver"] = json!("principal:forged"),
            "receipt-classification-id" => {
                receipt["detail"]["classification"]["proposal_id"] = json!(Uuid::new_v4())
            }
            "opening-hash" => opening["hash"] = json!(vec![0_u8; 32]),
            "opening-familiar" => opening["familiar"] = json!("other"),
            "opening-targets" => opening["targets"] = json!(["HEARTBEAT.md"]),
            "opening-channel" => opening["channel"] = json!("reflection"),
            "opening-time" => opening["submitted_at"] = json!("2000-01-01T00:00:00Z"),
            "opening-before-stage" => opening["decided_at"] = json!("2000-01-01T00:00:00Z"),
            "opening-deadline" => {
                let format = time::format_description::well_known::Rfc3339;
                let deadline = time::OffsetDateTime::parse(
                    opening["detail"]["deadline"].as_str().context("deadline")?,
                    &format,
                )?;
                opening["detail"]["deadline"] =
                    json!((deadline + time::Duration::seconds(1)).format(&format)?);
            }
            "opening-earliest" => {
                opening["detail"]["earliest_close"] = json!("2000-01-01T00:00:00Z")
            }
            "opening-replay" => {
                opening["detail"]["evidence_replay_hash_hex"] = json!("00".repeat(32))
            }
            "opening-regions" => {
                opening["detail"]["affected_regions"] = json!(["heartbeat_behavior"])
            }
            "opening-label" => opening["detail"]["approval_path_label"] = json!("human_review"),
            "opening-approver" => opening["approver"] = json!("principal:forged"),
            "opening-decision" => opening["decision"] = json!("forged"),
            "opening-thread" => opening["thread_id"] = json!(Uuid::new_v4()),
            _ => anyhow::bail!("unknown evidence mutation {change}"),
        }
        let raw = serde_json::to_vec_pretty(&value)?;
        let document = ProposalEnvelopeDocument::parse_preflighted(&raw)?;
        let new_path = home.join("pending").join(document.pending().file_name());
        crate::proposal_store::publish_new(home, &new_path, &raw)?;
        crate::proposal_store::remove_existing(path)?;
        // Each copied proposal gets its own append-only rows; original
        // receipts and audit triggers are never changed for these controls.
        for _ in 0..if change == "receipt-missing" {
            0
        } else if change == "receipt-duplicate" {
            2
        } else {
            1
        } {
            append_audit_copy(&conn, &new_id, "proposal_submitted", &receipt)
                .with_context(|| format!("inserting {change} submission control"))?;
        }
        for _ in 0..if change == "opening-missing" {
            0
        } else if change == "opening-duplicate" {
            2
        } else {
            1
        } {
            append_audit_copy(&conn, &new_id, "proposal_window_opened", &opening)
                .with_context(|| format!("inserting {change} opening control"))?;
        }
        Ok((new_path, new_id))
    }

    fn assert_no_terminal(home: &Path, id: &str) -> Result<()> {
        let conn = store::open_store(&store_path(home))?;
        assert!(proposal_terminal_event(&conn, id)?.is_none());
        Ok(())
    }

    #[test]
    fn both_gates_quarantine_unbound_or_malformed_original_evidence() -> Result<()> {
        for scheduler in [false, true] {
            for change in [
                "receipt-missing",
                "receipt-duplicate",
                "opening-missing",
                "opening-duplicate",
                "receipt-detail",
                "receipt-hash",
                "receipt-identity",
                "receipt-legacy-identity",
                "receipt-targets",
                "receipt-time",
                "receipt-familiar",
                "receipt-channel",
                "receipt-extra",
                "receipt-thread",
                "receipt-decision",
                "receipt-decided-time",
                "receipt-approver",
                "receipt-classification-id",
                "opening-hash",
                "opening-familiar",
                "opening-targets",
                "opening-channel",
                "opening-time",
                "opening-before-stage",
                "opening-deadline",
                "opening-earliest",
                "opening-replay",
                "opening-regions",
                "opening-label",
                "opening-approver",
                "opening-decision",
                "opening-thread",
            ] {
                let temp = tempfile::tempdir()?;
                let home = temp.path();
                let (path, id) = open_proposal(home)?;
                let (path, id) = fork_evidence(home, &path, &id, change)?;
                erase_window(&path)?;
                if scheduler {
                    assert_eq!(process_due_threads_proposals(home)?, 0, "{change}");
                } else {
                    let body = scheduled_decision_body(home, &id, None)?;
                    let response = decide_threads_proposal(home, &id, "approve", Some(&body))?;
                    assert_eq!(response.status, 409, "{change}: {}", response.body);
                    assert_eq!(
                        serde_json::from_str::<Value>(&response.body)?["quarantined"],
                        true,
                        "{change}: {}",
                        response.body
                    );
                }
                assert!(!path.exists(), "{change}");
                assert!(home.join("pending/quarantine").exists(), "{change}");
                assert_no_terminal(home, &id)?;
                assert_eq!(
                    std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                    b"before tools\n"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn forged_origin_cannot_be_replaced_by_expiry_or_rejection_proof() -> Result<()> {
        for change in ["actor", "claim-time", "purpose"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let now = time::OffsetDateTime::now_utc();
            let (path, id) =
                crate::threads_clock::with_test_time(home, now, || open_proposal(home))?;
            erase_window(&path)?;
            set_proposal_decision_failpoint(Some((
                ProposalDecisionFailpoint::ClaimBeforeValidation,
                id.clone(),
            )));
            assert!(decide_threads_proposal_automatic(home, &id, "reject", None).is_err());
            let mut document = read_pending_proposal_document(&path)?;
            let request = document
                .decision_request
                .as_mut()
                .context("automatic request")?;
            match change {
                "actor" => request.decision_actor = Some("principal:forged".to_string()),
                "claim-time" => request.claimed_at -= time::Duration::seconds(1),
                "purpose" => {
                    let conn = store::open_store(&store_path(home))?;
                    conn.execute("UPDATE coven_ward_audit_reservations SET purpose = 'forged' WHERE token = ?1", [format!("proposal:{id}:reject")])?;
                }
                _ => unreachable!(),
            }
            crate::proposal_store::replace_existing(
                &path,
                &document.serialize_with_decision(document.decision_request.as_ref(), None)?,
            )?;
            crate::threads_clock::with_test_time(
                home,
                now + time::Duration::days(31),
                || -> Result<()> {
                    assert_eq!(process_due_threads_proposals(home)?, 0, "{change}");
                    Ok(())
                },
            )?;
            assert!(!path.exists());
            assert!(home.join("pending/quarantine").exists());
            assert_no_terminal(home, &id)?;
        }
        Ok(())
    }

    fn rejection_reservation(home: &Path, id: &str) -> Result<Option<(String, i64)>> {
        use rusqlite::OptionalExtension;

        let conn = store::open_store(&store_path(home))?;
        conn.query_row(
            "SELECT purpose, reserved_bytes FROM coven_ward_audit_reservations
             WHERE token = ?1",
            [format!("proposal:{id}:reject")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("reading rejection reservation")
    }

    fn forged_cleanup_request(home: &Path, change: &str) -> Result<(PathBuf, String)> {
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::ClaimBeforeValidation,
            id.clone(),
        )));
        assert!(decide_threads_proposal_automatic(home, &id, "reject", None).is_err());
        let mut document = read_pending_proposal_document(&path)?;
        let conn = store::open_store(&store_path(home))?;
        assert_eq!(
            trusted_decision_approver(
                &conn,
                &id,
                "reject",
                document.decision_request.as_ref(),
                false,
            )?,
            TrustedProposalDecisionOrigin::Automatic
        );
        let actual_revision = document.revision()?;
        let request = document
            .decision_request
            .as_mut()
            .context("automatic request")?;
        request.decision_actor = Some("principal:forged".to_string());
        if change.contains("wrong-revision") {
            let wrong_revision = "0".repeat(64);
            assert_ne!(wrong_revision, actual_revision);
            request.expected_revision = Some(wrong_revision);
        }
        if change.contains("missing-revision") {
            request.revision_required = true;
            request.expected_revision = None;
        }
        if change.contains("replacement") {
            request.replacement_proposal_id = Some(Uuid::new_v4());
            request.replacement_proposal_revision = Some("0".repeat(64));
        }
        crate::proposal_store::replace_existing(
            &path,
            &document.serialize_with_decision(document.decision_request.as_ref(), None)?,
        )?;
        Ok((path, id))
    }

    fn assert_forged_cleanup_quarantines(days: i64, change: &str) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let now = time::OffsetDateTime::now_utc();
        let (path, id) = crate::threads_clock::with_test_time(home, now, || {
            forged_cleanup_request(home, change)
        })?;
        let evidence = std::fs::read(&path)?;
        let reservation = rejection_reservation(home, &id)?.context("bound reservation")?;
        let conn = store::open_store(&store_path(home))?;
        let submission = audit_source(&conn, &id, "proposal_submitted")?;
        let opening = audit_source(&conn, &id, "proposal_window_opened")?;
        drop(conn);
        crate::threads_clock::with_test_time(
            home,
            now + time::Duration::days(days),
            || -> Result<()> {
                let first = process_due_threads_proposals(home)?;
                let first_reservation = rejection_reservation(home, &id)?;
                let first_quarantined = home.join("pending/quarantine").is_dir();
                let second = process_due_threads_proposals(home)?;
                assert_eq!(
                    (first, second),
                    (0, 0),
                    "{change}, day {days}: cleanup must not launder the request on pass two"
                );
                assert!(
                    first_quarantined,
                    "{change}, day {days}: first pass must quarantine"
                );
                assert_eq!(first_reservation.as_ref(), Some(&reservation));
                assert_eq!(
                    rejection_reservation(home, &id)?.as_ref(),
                    Some(&reservation)
                );
                Ok(())
            },
        )?;
        assert!(!path.exists());
        assert!(find_any_pending_decision_claim(home, &id).is_none());
        let quarantine = std::fs::read_dir(home.join("pending/quarantine"))?
            .collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(quarantine.len(), 1);
        assert!(quarantine[0]
            .file_name()
            .to_string_lossy()
            .contains("decision-origin"));
        assert_eq!(std::fs::read(quarantine[0].path())?, evidence);
        assert_no_terminal(home, &id)?;
        assert_eq!(
            std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
            b"before tools\n"
        );
        let conn = store::open_store(&store_path(home))?;
        assert!(load_proposal_apply_intent(&conn, &id)?.is_none());
        assert_eq!(audit_source(&conn, &id, "proposal_submitted")?, submission);
        assert_eq!(audit_source(&conn, &id, "proposal_window_opened")?, opening);
        Ok(())
    }

    #[test]
    fn forged_origin_revision_cleanup_two_passes() -> Result<()> {
        assert_forged_cleanup_quarantines(0, "wrong-revision")
    }

    #[test]
    fn forged_origin_revision_cleanup_two_passes_past_retention() -> Result<()> {
        assert_forged_cleanup_quarantines(31, "wrong-revision")
    }

    #[test]
    fn forged_origin_missing_revision_and_replacement_cleanup() -> Result<()> {
        for days in [0, 31] {
            for change in [
                "missing-revision",
                "replacement",
                "wrong-revision-and-replacement",
                "missing-revision-and-replacement",
            ] {
                assert_forged_cleanup_quarantines(days, change)?;
            }
        }
        Ok(())
    }

    #[test]
    fn valid_origin_revision_cleanup_retains_normal_retry() -> Result<()> {
        for days in [0, 31] {
            for missing in [false, true] {
                let temp = tempfile::tempdir()?;
                let home = temp.path();
                let now = time::OffsetDateTime::now_utc();
                let (path, id) =
                    crate::threads_clock::with_test_time(home, now, || open_proposal(home))?;
                let body = json!({
                    "expectedRevision": (!missing).then(|| proposal_revision_from_pending(&path)).transpose()?,
                    "replacementProposalId": Uuid::new_v4(),
                    "replacementProposalRevision": "0".repeat(64),
                }).to_string();
                set_proposal_decision_failpoint(Some((
                    ProposalDecisionFailpoint::ClaimBeforeValidation,
                    id.clone(),
                )));
                assert!(decide_threads_proposal(home, &id, "reject", Some(&body)).is_err());
                erase_window(&path)?;
                crate::threads_clock::with_test_time(
                    home,
                    now + time::Duration::days(days),
                    || -> Result<()> {
                        let response =
                            decide_threads_proposal_automatic(home, &id, "reject", None)?;
                        assert_eq!(response.status, 409, "{}", response.body);
                        assert_eq!(
                            serde_json::from_str::<Value>(&response.body)?["why"],
                            if missing {
                                "proposal-revision-required"
                            } else {
                                "proposal-revision-mismatch"
                            }
                        );
                        assert!(read_pending_proposal_document(&path)?
                            .decision_request
                            .is_none());
                        assert!(rejection_reservation(home, &id)?.is_none());
                        assert!(!home.join("pending/quarantine").exists());
                        assert_no_terminal(home, &id)?;
                        assert_eq!(process_due_threads_proposals(home)?, 1);
                        assert_eq!(process_due_threads_proposals(home)?, 0);
                        assert_closed(home, &id, None)
                    },
                )?;
            }
        }
        Ok(())
    }

    #[test]
    fn valid_origin_bad_replacement_preserves_its_bound_request() -> Result<()> {
        for days in [0, 31] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let now = time::OffsetDateTime::now_utc();
            let (path, id) =
                crate::threads_clock::with_test_time(home, now, || open_proposal(home))?;
            erase_window(&path)?;
            let body = json!({
                "replacementProposalId": Uuid::new_v4(),
                "replacementProposalRevision": "0".repeat(64),
            })
            .to_string();
            set_proposal_decision_failpoint(Some((
                ProposalDecisionFailpoint::ClaimBeforeValidation,
                id.clone(),
            )));
            assert!(decide_threads_proposal_automatic(home, &id, "reject", Some(&body)).is_err());
            let evidence = std::fs::read(&path)?;
            let reservation = rejection_reservation(home, &id)?.context("bound reservation")?;
            crate::threads_clock::with_test_time(
                home,
                now + time::Duration::days(days),
                || -> Result<()> {
                    let response = decide_threads_proposal_automatic(home, &id, "reject", None)?;
                    assert_eq!(response.status, 409, "{}", response.body);
                    assert_eq!(
                        serde_json::from_str::<Value>(&response.body)?["why"],
                        "proposal-replacement-not-found"
                    );
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    Ok(())
                },
            )?;
            let claim =
                find_pending_decision_claim(home, &id, "reject").context("retained claim")?;
            assert_eq!(std::fs::read(claim)?, evidence);
            assert_eq!(
                rejection_reservation(home, &id)?.as_ref(),
                Some(&reservation)
            );
            assert!(!home.join("pending/quarantine").exists());
            assert_no_terminal(home, &id)?;
        }
        Ok(())
    }

    #[test]
    fn copied_canonical_evidence_still_proves_only_rejection() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        let (path, id) = fork_evidence(home, &path, &id, "valid")?;
        erase_window(&path)?;
        assert_eq!(process_due_threads_proposals(home)?, 1);
        assert_closed(home, &id, None)
    }

    #[test]
    fn changed_thread_cannot_inherit_the_original_opened_window() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        value["pending"]["thread_id"] = json!(Uuid::new_v4());
        crate::proposal_store::replace_existing(&path, &serde_json::to_vec_pretty(&value)?)?;
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(home.join("pending/quarantine").exists());
        assert_no_terminal(home, &id)
    }

    #[test]
    fn applying_sidecar_alone_is_not_rejection_authority() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        let document = read_pending_proposal_document(&path)?;
        let state = ProposalApplyingState {
            decision: "approve".to_string(),
            recovery_commitment: vec![0; 32],
            baseline_snapshot: None,
            weave_hash: vec![0; 32],
            before_images: Vec::new(),
            rationale: None,
            probe_summary: None,
        };
        crate::proposal_store::replace_existing(
            &path,
            &document.serialize_with_decision(None, Some(&state))?,
        )?;
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(home.join("pending/quarantine").exists());
        assert_no_terminal(home, &id)
    }

    #[test]
    fn malformed_review_kind_cannot_bypass_decision_origin() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        erase_window(&path)?;
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::ClaimBeforeValidation,
            id.clone(),
        )));
        assert!(decide_threads_proposal_automatic(home, &id, "reject", None).is_err());
        let mut value: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        value["reviewKind"] = json!("automatic");
        value["decisionRequest"]["decisionActor"] = json!("principal:forged");
        crate::proposal_store::replace_existing(&path, &serde_json::to_vec_pretty(&value)?)?;
        let response = decide_threads_proposal_automatic(home, &id, "reject", None)?;
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["quarantined"],
            true
        );
        assert_no_terminal(home, &id)
    }

    #[test]
    fn applied_effects_remain_preserved_even_if_the_sidecar_is_removed() -> Result<()> {
        for orphan in [false, true] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let now = time::OffsetDateTime::now_utc();
            let (_, id) = crate::threads_clock::with_test_time(home, now, || open_proposal(home))?;
            crate::threads_clock::with_test_time(
                home,
                now + time::Duration::hours(2),
                || -> Result<()> {
                    set_proposal_decision_failpoint(Some((
                        ProposalDecisionFailpoint::ApplyBeforeAudit,
                        id.clone(),
                    )));
                    let body = scheduled_decision_body(home, &id, None)?;
                    assert!(decide_threads_proposal(home, &id, "approve", Some(&body)).is_err());
                    Ok(())
                },
            )?;
            let claim =
                find_pending_decision_claim(home, &id, "approve").context("applying claim")?;
            assert_eq!(
                std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                b"after tools\n"
            );
            erase_window(&claim)?;
            if orphan {
                let document = read_pending_proposal_document(&claim)?;
                crate::proposal_store::replace_existing(
                    &claim,
                    &document.serialize_with_decision(document.decision_request.as_ref(), None)?,
                )?;
            }
            let evidence = std::fs::read(&claim)?;
            assert_eq!(process_due_threads_proposals(home)?, 0);
            assert!(!claim.exists());
            let quarantined = std::fs::read_dir(home.join("pending/quarantine"))?
                .collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(quarantined.len(), 1);
            assert_eq!(std::fs::read(quarantined[0].path())?, evidence);
            assert_eq!(
                std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                b"after tools\n"
            );
            let conn = store::open_store(&store_path(home))?;
            assert!(load_proposal_apply_intent(&conn, &id)?.is_some());
            assert_no_terminal(home, &id)?;
        }
        Ok(())
    }

    #[test]
    fn canonical_but_replaced_materialized_evidence_cannot_close_the_original_window() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (path, id) = open_proposal(home)?;
        let document = read_pending_proposal_document(&path)?;
        let scheduled = document.scheduled().context("scheduled proposal")?;
        let mut pending = scheduled.pending().clone();
        pending.edits[0].contents =
            coven_threads_core::StagedContents::from_bytes(b"forged tools\n");
        let diff =
            coven_threads_core::MaterializedDiff::try_new(vec![coven_threads_core::SurfaceDiff {
                surface: pending.edits[0].surface.clone(),
                before: Some(b"before tools\n".to_vec()),
                after: Some(b"forged tools\n".to_vec()),
            }])
            .map_err(anyhow::Error::msg)?;
        let evidence =
            coven_threads_core::SurfaceRegionRegistry::default_registry().classify_all(&diff);
        let mut classification = scheduled.classification().clone();
        classification.approval_path = coven_threads_core::ApprovalPath::HumanApproval;
        classification.evidence_replay_hash =
            coven_threads_core::evidence_replay_hash(&diff, &evidence);
        let forged =
            crate::proposal_scheduler::ScheduledProposal::try_new(pending, classification, diff)?;
        let mut value = serde_json::to_value(forged)?;
        value["identityEvidence"] = json!(document.identity_evidence);
        let raw = serde_json::to_vec_pretty(&value)?;
        ProposalEnvelopeDocument::parse_preflighted(&raw)?;
        crate::proposal_store::replace_existing(&path, &raw)?;
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(home.join("pending/quarantine").exists());
        assert_no_terminal(home, &id)?;
        assert_eq!(
            std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
            b"before tools\n"
        );
        Ok(())
    }
}

mod publication_reconcile {
    use super::*;

    fn interrupted_expiring_approval(home: &Path) -> Result<(PathBuf, String)> {
        let staged_at = time::OffsetDateTime::now_utc() - time::Duration::days(31);
        crate::threads_clock::with_test_time(home, staged_at, || {
            let (_, id) = stage_scheduled_reviewed_edit(
                home,
                coven_threads_core::ApprovalPath::HumanApproval,
                staged_at,
            )?;
            set_proposal_decision_failpoint(Some((
                ProposalDecisionFailpoint::ApplyIntentBeforeWrite,
                id.clone(),
            )));
            let response = decide_threads_proposal(
                home,
                &id,
                "approve",
                Some(&scheduled_decision_body(home, &id, None)?),
            );
            assert!(
                response.is_err(),
                "approval must reach the pre-write crash seam"
            );
            let claim = find_pending_decision_claim(home, &id, "approve").context("apply claim")?;
            Ok((claim, id))
        })
    }

    #[test]
    fn expiry_resumes_after_supersession_capacity_failure() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = interrupted_expiring_approval(home)?;
        let original_claim = std::fs::read(&claim)?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert!(proposal_recovery_is_proven_unapplied(
            home,
            &conn,
            &read_pending_proposal_document(&claim)?
        ));
        let limit: i64 = conn.query_row(
            "SELECT limit_bytes FROM coven_ward_audit_capacity WHERE singleton = 1",
            [],
            |row| row.get(0),
        )?;
        conn.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes = used_bytes WHERE singleton = 1",
            [],
        )?;
        drop(conn);
        let response = expire_threads_proposal(home, &id)?;
        assert_eq!(response.status, 507, "{}", response.body);
        assert_eq!(std::fs::read(&claim)?, original_claim);
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (purpose, reserved): (String, i64) = conn.query_row(
            "SELECT purpose, reserved_bytes FROM coven_ward_audit_reservations WHERE token = ?1",
            [format!("proposal:{id}:approve")],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert!(purpose.contains("|superseded-by:proposal-expiry:"));
        assert_eq!(reserved, 0);
        conn.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes = ?1 WHERE singleton = 1",
            [limit],
        )?;
        drop(conn);

        assert_eq!(
            process_due_threads_proposals(home)?,
            1,
            "bound expiry must resume"
        );
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_proposal_expired_without_apply(home, &id)?;
        assert!(!claim.exists());
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (intents, terminals): (i64, i64) = conn.query_row(
            "SELECT SUM(decision = 'proposal-apply-intent'),
                    SUM(event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed'))
             FROM ward_audit WHERE proposal_id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((intents, terminals), (1, 1));
        Ok(())
    }

    #[test]
    fn expiry_resumes_every_durable_supersession_boundary() -> Result<()> {
        for boundary in 0..5 {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let (mut claim, id) = interrupted_expiring_approval(home)?;
            let document = read_pending_proposal_document(&claim)?;
            let request = proposal_expiry_request(&document)?;
            let purpose = bound_proposal_decision_purpose("proposal-expiry", &request)?;
            let store_path = home.join("coven.sqlite3");
            let conn = store::open_store(&store_path)?;
            assert!(proposal_recovery_is_proven_unapplied(
                home, &conn, &document
            ));
            mark_proposal_reservations_superseded_by_expiry(&conn, &id, &purpose)?;
            if boundary >= 1 {
                store::WardAuditReservation::acquire(
                    &conn,
                    &store_path,
                    format!("proposal:{id}:expiry"),
                    &purpose,
                    proposal_decision_audit_reservation_bytes(&conn, "reject")?,
                )?
                .preserve()?;
            }
            if boundary >= 2 {
                crate::proposal_store::replace_existing_for_terminal_decision(
                    &claim,
                    &document.serialize_with_decision(Some(&request), None)?,
                )?;
            }
            if boundary >= 3 {
                let renamed = claim.with_file_name(
                    claim
                        .file_name()
                        .context("claim name")?
                        .to_string_lossy()
                        .replace(".approve.deciding", ".reject.deciding"),
                );
                crate::proposal_store::rename_existing(&claim, &renamed)?;
                claim = renamed;
            }
            if boundary >= 4 {
                release_superseded_proposal_reservations(&conn, Uuid::parse_str(&id)?)?;
            }
            drop(conn);

            assert_eq!(
                process_due_threads_proposals(home)?,
                1,
                "boundary {boundary}"
            );
            assert_eq!(
                process_due_threads_proposals(home)?,
                0,
                "boundary {boundary}"
            );
            assert_proposal_expired_without_apply(home, &id)?;
            assert!(!claim.exists(), "boundary {boundary}");
            let conn = store::open_store(&store_path)?;
            let reservations: i64 = conn.query_row(
                "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token LIKE ?1",
                [format!("proposal:{id}:%")],
                |row| row.get(0),
            )?;
            assert_eq!(reservations, 0, "boundary {boundary}");
            let (intents, terminals): (i64, i64) = conn.query_row(
                "SELECT SUM(decision = 'proposal-apply-intent'),
                        SUM(event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed'))
                 FROM ward_audit WHERE proposal_id = ?1",
                [&id], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!((intents, terminals), (1, 1), "boundary {boundary}");
        }
        Ok(())
    }

    #[test]
    fn expiry_marker_does_not_prove_changed_bytes_unapplied() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = interrupted_expiring_approval(home)?;
        let document = read_pending_proposal_document(&claim)?;
        let purpose = bound_proposal_decision_purpose(
            "proposal-expiry",
            &proposal_expiry_request(&document)?,
        )?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert!(proposal_recovery_is_proven_unapplied(
            home, &conn, &document
        ));
        mark_proposal_reservations_superseded_by_expiry(&conn, &id, &purpose)?;
        drop(conn);
        std::fs::write(home.join("familiars/sage/reviewed/skill.md"), b"after")?;
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(claim.exists());
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert!(proposal_terminal_event(&conn, &id)?.is_none());
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            b"after"
        );
        Ok(())
    }

    #[test]
    fn expiry_resumes_superseded_legacy_apply_without_request_sidecar() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = crate::threads_clock::with_test_time(
            home,
            time::OffsetDateTime::now_utc() - time::Duration::days(31),
            || historical_coherence_claim(home, 2, false),
        )?;
        let mut document = read_pending_proposal_document(&claim)?;
        document.decision_request = None;
        crate::proposal_store::replace_existing(
            &claim,
            &document.serialize_with_decision(None, document.decision_state.as_ref())?,
        )?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert!(proposal_recovery_is_proven_unapplied(
            home, &conn, &document
        ));
        let purpose = bound_proposal_decision_purpose(
            "proposal-expiry",
            &proposal_expiry_request(&document)?,
        )?;
        mark_proposal_reservations_superseded_by_expiry(&conn, &id, &purpose)?;
        drop(conn);
        assert_eq!(process_due_threads_proposals(home)?, 1);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!claim.exists());
        assert_proposal_expired_without_apply(home, &id)?;
        Ok(())
    }

    // Exact 0f861716 decision producer: no actor or replacement fields, a
    // plain reservation purpose, and the writer (not a proven decider) in
    // the append-only intent. Version 3 models the 8d48 baseline snapshot.
    fn historical_coherence_claim(
        home: &Path,
        version: u8,
        apply: bool,
    ) -> Result<(PathBuf, String)> {
        let workspace = seed_warded_familiar(home)?;
        std::fs::create_dir_all(workspace.join("reviewed"))?;
        std::fs::write(workspace.join("reviewed/skill.md"), b"before")?;
        let staged = post_edits(
            home,
            r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
        )?;
        assert_eq!(staged.status, 202, "{}", staged.body);
        let staged: Value = serde_json::from_str(&staged.body)?;
        let path = PathBuf::from(staged["pendingPath"].as_str().context("pending path")?);
        historical_claim_from_pending(home, &path, version, apply)
    }

    fn historical_claim_from_pending(
        home: &Path,
        path: &Path,
        version: u8,
        apply: bool,
    ) -> Result<(PathBuf, String)> {
        let workspace = home.join("familiars/sage");
        let document = read_pending_proposal_document(path)?;
        let pending = document.pending();
        let scheduled = document.scheduled();
        let review_kind = PendingReviewKind::from_stored_value(document.review_kind.as_deref())
            .context("historical review kind")?;
        let id = pending.id.to_string();
        let now = time::OffsetDateTime::now_utc();
        let request: ProposalDecisionRequest = serde_json::from_value(json!({
            "decision": "approve",
            "rationale": "historical approval",
            "claimedAt": now,
            "expectedRevision": scheduled.map(|_| document.revision()).transpose()?,
            "revisionRequired": true,
        }))?;
        let config = ward::WardConfig::load(&workspace)?.context("Ward config")?;
        let authorization = authorization_from_writer(&pending.writer);
        let ward = ward::Ward::new(&workspace, config.clone())?;
        let edits = staged_edits_to_ward_edits(pending)?;
        let targets: Vec<String> = edits.iter().map(|edit| edit.target.clone()).collect();
        let adjudication = ward.evaluate(&ward::Proposal {
            targets: targets.clone(),
            authorization: authorization.clone(),
        });
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let state = if scheduled.is_some() {
            crate::threads_gate::build_weave_state_for_writer_at(
                &conn,
                "sage",
                &workspace,
                &config,
                &targets,
                false,
                now,
                Some(&pending.writer),
            )?
        } else {
            crate::threads_gate::build_weave_state_at(
                &conn,
                "sage",
                &workspace,
                &config,
                &[],
                false,
                now,
            )?
        };
        let reports =
            crate::ward_probes::run_at_staging(&workspace, &config, &edits, &authorization)?;
        let before_images = proposal_before_images(
            &workspace,
            &adjudication.decisions,
            scheduled,
            review_kind,
            (review_kind == PendingReviewKind::Coherence).then_some(reports.as_slice()),
            &mut ward::validate_file_edit_budget(&edits)?,
        )?;
        let commitment = if version == 2 {
            historical_v2_commitment(&conn, &config, &document, &targets)?
        } else {
            proposal_recovery_commitment(
                &config,
                &document,
                ProposalRecoveryContext {
                    coven_home: home,
                    workspace: &workspace,
                    familiar_id: "sage",
                    authorization: &authorization,
                    baseline_snapshot: &state.baseline_snapshot,
                    identity_context: None,
                    require_bound_identity_context: false,
                    version: ProposalRecoveryVersion::V3,
                },
            )?
        };
        let applying = ProposalApplyingState {
            decision: "approve".to_string(),
            recovery_commitment: commitment,
            baseline_snapshot: (version == 3).then_some(state.baseline_snapshot),
            weave_hash: state.weave.weave_hash().to_vec(),
            before_images,
            rationale: request.rationale.clone(),
            probe_summary: (review_kind == PendingReviewKind::Coherence).then(|| {
                coherence_decision_evidence(
                    document.probes.as_deref(),
                    &workspace,
                    &config,
                    pending,
                )
                .summary
            }),
        };
        let reservation = store::WardAuditReservation::acquire(
            &conn,
            &home.join("coven.sqlite3"),
            format!("proposal:{id}:approve"),
            "proposal-approval",
            proposal_decision_audit_reservation_bytes(&conn, "approve")?,
        )?;
        append_proposal_apply_intent(
            &conn,
            &id,
            "sage",
            Some(&pending.writer),
            &targets,
            &applying,
            pending.channel,
            now,
        )?;
        reservation.preserve()?;
        let claim = path.with_file_name(format!(
            "{}.approve.deciding",
            path.file_name().context("filename")?.to_string_lossy()
        ));
        crate::proposal_store::rename_existing(path, &claim)?;
        persist_proposal_applying_state(&claim, &document, Some(&request), &applying)?;
        if apply {
            let expected_before = proposal_expected_before(&applying)?;
            let expected_resolved =
                proposal_expected_resolved_surfaces(&applying, &adjudication.decisions)?;
            let report = apply_after_review_approval(
                &ward,
                review_kind,
                &edits,
                &authorization,
                ApprovedApplyContext {
                    scheduled,
                    expected_before: &expected_before,
                    expected_resolved: &expected_resolved,
                },
                ward::ApprovedApplyMode::Initial,
                None,
            )?;
            assert!(report
                .changes
                .iter()
                .all(|change| change.disposition == ward::Disposition::Applied));
        }
        Ok((claim, id))
    }

    fn historical_v3_scheduled_pending(home: &Path) -> Result<(PathBuf, String)> {
        historical_v3_scheduled_pending_with_receipt(home, |receipt| receipt)
    }

    fn historical_v3_scheduled_pending_with_receipt(
        home: &Path,
        receipt_fields: impl FnOnce(Value) -> Value,
    ) -> Result<(PathBuf, String)> {
        seed_retired_ward_familiar(home, human_review_retired_ward())?;
        migrate_retired_ward(home)?;
        let staged = post_edits(
            home,
            r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
        )?;
        assert_eq!(staged.status, 202, "{}", staged.body);
        let staged: Value = serde_json::from_str(&staged.body)?;
        let original_path = PathBuf::from(staged["pendingPath"].as_str().context("pending path")?);
        let original_id = staged["proposalId"].as_str().context("proposal id")?;
        let mut value: Value = serde_json::from_slice(&std::fs::read(&original_path)?)?;
        let id = Uuid::new_v4();
        value["pending"]["id"] = json!(id);
        value["classification"]["proposal_id"] = json!(id);
        let raw = serde_json::to_vec_pretty(&value)?;
        let document = ProposalEnvelopeDocument::parse_preflighted(&raw)?;
        let scheduled = document.scheduled().context("scheduled fixture")?;
        assert!(document.identity_evidence.is_some());
        let path = home.join("pending").join(document.pending().file_name());
        crate::proposal_store::publish_new(home, &path, &raw)?;
        crate::proposal_store::remove_existing(&original_path)?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        // The exact 8d48 submission detail predates identity_evidence.
        // Insert its own receipt; never rewrite an append-only audit row.
        let receipt = receipt_fields(json!({
            "detail": {
                "classification": scheduled.classification(),
                "veto_deadline": scheduled.veto_deadline(),
                "earliest_close": scheduled.earliest_close(),
            },
            "files_touched": document.pending().edits.iter()
                .map(|edit| edit.surface.as_str()).collect::<Vec<_>>(),
            "submitted_at": document.pending().staged_at
                .format(&time::format_description::well_known::Rfc3339)?,
        }));
        conn.execute(
            "INSERT INTO ward_audit (
                event_type, proposal_id, familiar_id, ward_hash, tier, decision,
                detail, files_touched, channel, thread_id, submitted_at, decided_at
             ) SELECT event_type, ?1, familiar_id, ward_hash, tier, decision,
                ?2, ?4, channel, thread_id, ?5, decided_at
             FROM ward_audit WHERE proposal_id = ?3 AND event_type = 'proposal_submitted'",
            rusqlite::params![
                id.to_string(),
                serde_json::to_string(&receipt["detail"])?,
                original_id,
                serde_json::to_string(&receipt["files_touched"])?,
                receipt["submitted_at"]
                    .as_str()
                    .context("receipt submitted time")?,
            ],
        )?;
        drop(conn);
        Ok((path, id.to_string()))
    }

    fn historical_v3_scheduled_claim(home: &Path) -> Result<(PathBuf, String)> {
        let (path, _) = historical_v3_scheduled_pending(home)?;
        historical_claim_from_pending(home, &path, 3, true)
    }

    #[test]
    fn historical_pending_receipt_expires_without_apply_and_releases_quota() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let staged_at = time::OffsetDateTime::now_utc();
        let (path, id) = crate::threads_clock::with_test_time(home, staged_at, || {
            historical_v3_scheduled_pending(home)
        })?;
        let document = read_pending_proposal_document(&path)?;
        assert!(document.decision_request.is_none());
        assert!(document.decision_state.is_none());
        assert!(matches!(
            document
                .scheduled()
                .context("scheduled proposal")?
                .classification()
                .approval_path,
            coven_threads_core::ApprovalPath::HumanApproval
                | coven_threads_core::ApprovalPath::HumanApprovalWithRationale
        ));
        let target = home.join("familiars/sage/TOOLS.md");
        let before = std::fs::read(&target)?;
        let modified = std::fs::metadata(&target)?.modified()?;
        crate::threads_clock::with_test_time(
            home,
            staged_at + time::Duration::days(31),
            || -> Result<()> {
                assert_eq!(
                    process_due_threads_proposals(home)?,
                    1,
                    "an undecided historical receipt must not block retention expiry"
                );
                assert_eq!(process_due_threads_proposals(home)?, 0);
                Ok(())
            },
        )?;
        crate::threads_clock::with_test_time(
            home,
            staged_at + time::Duration::days(32),
            || -> Result<()> {
                assert_eq!(process_due_threads_proposals(home)?, 0);
                Ok(())
            },
        )?;
        assert!(!path.exists());
        let entries =
            std::fs::read_dir(home.join("pending"))?.collect::<std::io::Result<Vec<_>>>()?;
        assert!(!entries.iter().any(|entry| entry
            .file_name()
            .to_str()
            .is_some_and(crate::proposal_store::is_active_proposal_file)));
        assert_eq!(std::fs::read(&target)?, before);
        assert_eq!(std::fs::metadata(&target)?.modified()?, modified);
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (expired, other_terminals, intents): (i64, i64, i64) = conn.query_row(
            "SELECT SUM(event_type = 'proposal_rejected' AND decision = 'expired'),
                    SUM(event_type IN ('proposal_approved', 'proposal_vetoed')
                        OR (event_type = 'proposal_rejected' AND decision != 'expired')),
                    SUM(decision = 'proposal-apply-intent')
             FROM ward_audit WHERE proposal_id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((expired, other_terminals, intents), (1, 0, 0));
        Ok(())
    }

    #[test]
    fn historical_pending_receipt_still_requires_review_before_retention() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let staged_at = time::OffsetDateTime::now_utc();
        let (path, id) = crate::threads_clock::with_test_time(home, staged_at, || {
            historical_v3_scheduled_pending(home)
        })?;
        let target = home.join("familiars/sage/TOOLS.md");
        let before = std::fs::read(&target)?;
        crate::threads_clock::with_test_time(
            home,
            staged_at + time::Duration::days(29),
            || -> Result<()> {
                assert_eq!(process_due_threads_proposals(home)?, 0);
                let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
                assert_eq!(response.status, 409, "{}", response.body);
                assert_eq!(
                    serde_json::from_str::<Value>(&response.body)?["why"],
                    "proposal-decision-review-required"
                );
                Ok(())
            },
        )?;
        let document = read_pending_proposal_document(&path)?;
        assert!(document.decision_request.is_none());
        assert!(document.decision_state.is_none());
        assert!(!home.join("pending/quarantine").exists());
        assert_eq!(std::fs::read(&target)?, before);
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        assert!(proposal_terminal_event(&conn, &id)?.is_none());
        Ok(())
    }

    #[test]
    fn historical_pending_retention_does_not_trust_invalid_receipts() -> Result<()> {
        for change in [
            "malformed",
            "current-identity",
            "classification",
            "targets",
            "staged-at",
        ] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged_at = time::OffsetDateTime::now_utc();
            let mismatched_time = (staged_at - time::Duration::days(1))
                .format(&time::format_description::well_known::Rfc3339)?;
            let (path, id) = crate::threads_clock::with_test_time(home, staged_at, || {
                historical_v3_scheduled_pending_with_receipt(home, |mut receipt| {
                    match change {
                        "malformed" => receipt["detail"] = json!("not a submission receipt"),
                        "current-identity" => {
                            receipt["detail"]["identity_evidence"] = json!(vec![0_u8; 32])
                        }
                        "classification" => {
                            receipt["detail"]["classification"]["path_tier_floor"] = json!(4)
                        }
                        "targets" => receipt["files_touched"] = json!(["PROFILE.md"]),
                        "staged-at" => receipt["submitted_at"] = json!(mismatched_time),
                        _ => {}
                    }
                    receipt
                })
            })?;
            let target = home.join("familiars/sage/TOOLS.md");
            let before = std::fs::read(&target)?;
            crate::threads_clock::with_test_time(
                home,
                staged_at + time::Duration::days(31),
                || -> Result<()> {
                    assert_eq!(process_due_threads_proposals(home)?, 0, "{change}");
                    assert_eq!(process_due_threads_proposals(home)?, 0, "{change}");
                    Ok(())
                },
            )?;
            assert!(!path.exists(), "{change} must be quarantined");
            assert!(home.join("pending/quarantine").exists(), "{change}");
            assert_eq!(std::fs::read(&target)?, before, "{change}");
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            assert!(proposal_terminal_event(&conn, &id)?.is_none(), "{change}");
        }
        Ok(())
    }

    #[test]
    fn historical_pending_retention_does_not_expire_unproven_applying_effects() -> Result<()> {
        for pending_name in [false, true] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged_at = time::OffsetDateTime::now_utc();
            let (claim, id) = crate::threads_clock::with_test_time(home, staged_at, || {
                historical_v3_scheduled_claim(home)
            })?;
            let mut document = read_pending_proposal_document(&claim)?;
            document
                .decision_state
                .as_mut()
                .context("applying state")?
                .recovery_commitment[0] ^= 1;
            let raw = document.serialize_with_decision(
                document.decision_request.as_ref(),
                document.decision_state.as_ref(),
            )?;
            crate::proposal_store::replace_existing(&claim, &raw)?;
            let path = if pending_name {
                let pending = home.join("pending").join(document.pending().file_name());
                crate::proposal_store::rename_existing(&claim, &pending)?;
                pending
            } else {
                claim
            };
            crate::threads_clock::with_test_time(
                home,
                staged_at + time::Duration::days(31),
                || -> Result<()> {
                    let conn = store::open_store(&home.join("coven.sqlite3"))?;
                    assert!(!proposal_retention_expired(
                        home,
                        &conn,
                        &document,
                        crate::threads_clock::now(home)?
                    )?);
                    drop(conn);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    Ok(())
                },
            )?;
            assert_eq!(std::fs::read(&path)?, raw);
            assert_eq!(
                std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                b"after tools\n"
            );
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            assert!(proposal_terminal_event(&conn, &id)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn historical_v3_scheduled_receipt_recovers_bound_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = historical_v3_scheduled_claim(home)?;
        let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
        assert_eq!(response.status, 200, "{}", response.body);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!claim.exists());
        assert_eq!(
            std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
            b"after tools\n"
        );
        Ok(())
    }

    #[test]
    fn historical_receipt_does_not_accept_changed_identity_or_current_origin() -> Result<()> {
        for change in ["identity-binding", "current-origin"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let (claim, id) = historical_v3_scheduled_claim(home)?;
            let mut document = read_pending_proposal_document(&claim)?;
            if change == "identity-binding" {
                document
                    .identity_evidence
                    .as_mut()
                    .context("identity binding")?[0] ^= 1;
            } else {
                let request = document
                    .decision_request
                    .as_mut()
                    .context("historical request")?;
                request.decision_actor = Some(OWNER_LOCAL_DECISION_ACTOR.to_string());
                let purpose =
                    bound_proposal_decision_purpose("proposal-approval-owner-local", request)?;
                let conn = store::open_store(&home.join("coven.sqlite3"))?;
                conn.execute(
                    "UPDATE coven_ward_audit_reservations SET purpose = ?1 WHERE token = ?2",
                    rusqlite::params![purpose, format!("proposal:{id}:approve")],
                )?;
            }
            crate::proposal_store::replace_existing(
                &claim,
                &document.serialize_with_decision(
                    document.decision_request.as_ref(),
                    document.decision_state.as_ref(),
                )?,
            )?;
            let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
            assert_eq!(response.status, 409, "{change}: {}", response.body);
            assert_eq!(
                serde_json::from_str::<Value>(&response.body)?["why"],
                "proposal-decision-review-required"
            );
            assert!(claim.exists());
            assert_eq!(
                std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                b"after tools\n"
            );
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            assert!(proposal_terminal_event(&conn, &id)?.is_none());
        }
        Ok(())
    }

    fn historical_v2_commitment(
        conn: &rusqlite::Connection,
        config: &ward::WardConfig,
        document: &ProposalEnvelopeDocument,
        targets: &[String],
    ) -> Result<Vec<u8>> {
        assert!(config.identity_invariants.is_empty());
        assert!(config.editable.is_none() && config.approval_tiers.is_none());
        // Literal field order from 0f861716's WardConfig, independent of
        // the current Rust struct and the compatibility encoder under test.
        let config_bytes = format!(
            "{{\"principal_key_fingerprint\":{},\"surface\":{},\"protected_surface\":{},\"default_tier\":{},\"probe\":{}}}",
            serde_json::to_string(&config.principal_key_fingerprint)?,
            serde_json::to_string(&config.surface)?,
            serde_json::to_string(&config.protected_surface)?,
            serde_json::to_string(&config.default_tier)?,
            serde_json::to_string(&config.probe)?,
        ).into_bytes();
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"coven:proposal-decision-recovery:v2");
        hasher.update(&(config_bytes.len() as u64).to_be_bytes());
        hasher.update(&config_bytes);
        let authority = document.authority_bytes()?;
        hasher.update(&(authority.len() as u64).to_be_bytes());
        hasher.update(&authority);
        let mut targets = targets.to_vec();
        targets.sort();
        for target in targets {
            hasher.update(&(target.len() as u64).to_be_bytes());
            hasher.update(target.as_bytes());
            match crate::threads_gate::load_baseline(conn, "sage", &target)? {
                Some(bytes) => {
                    hasher.update(&[1]);
                    hasher.update(&(bytes.len() as u64).to_be_bytes());
                    hasher.update(&bytes);
                }
                None => {
                    hasher.update(&[0]);
                }
            }
        }
        Ok(hasher.finalize().as_bytes().to_vec())
    }

    #[test]
    fn historical_v3_request_recovers_applied_bytes_without_inventing_actor() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = historical_coherence_claim(home, 3, true)?;
        let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
        assert_eq!(
            response.status, 200,
            "8d48 request is valid historical data: {}",
            response.body
        );
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!claim.exists());
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            b"after"
        );
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let (count, actor): (i64, Option<String>) = conn.query_row(
            "SELECT COUNT(*), approver FROM ward_audit
             WHERE proposal_id = ?1 AND event_type = 'proposal_approved'",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(count, 1);
        assert_eq!(
            actor.as_deref(),
            Some(HISTORICAL_UNKNOWN_DECISION_ACTOR),
            "historical writer must not be invented as the decision actor"
        );
        let detail: String = conn.query_row(
            "SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_approved'",
            [&id], |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&detail)?["decisionOrigin"]["kind"],
            "historical_unknown"
        );
        Ok(())
    }

    #[test]
    fn historical_v2_request_recovers_exact_main_commitment() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = historical_coherence_claim(home, 2, true)?;
        let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
        assert_eq!(
            response.status, 200,
            "0f861716 request and encoding must recover: {}",
            response.body
        );
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!claim.exists());
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            b"after"
        );
        Ok(())
    }

    #[test]
    fn historical_recovery_preserves_applied_file_identity_and_single_terminal() -> Result<()> {
        for version in [2, 3] {
            for applied in [false, true] {
                let temp = tempfile::tempdir()?;
                let home = temp.path();
                let (claim, id) = historical_coherence_claim(home, version, applied)?;
                let target = home.join("familiars/sage/reviewed/skill.md");
                let before = std::fs::metadata(&target)?;
                assert_eq!(
                    process_due_threads_proposals(home)?,
                    1,
                    "v{version} applied={applied}"
                );
                assert_eq!(process_due_threads_proposals(home)?, 0);
                assert!(!claim.exists());
                assert_eq!(std::fs::read(&target)?, b"after");
                if applied {
                    let after = std::fs::metadata(&target)?;
                    assert_eq!(after.modified()?, before.modified()?);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
                    }
                }
                let conn = store::open_store(&home.join("coven.sqlite3"))?;
                let (intents, terminals): (i64, i64) = conn.query_row(
                    "SELECT SUM(decision = 'proposal-apply-intent'),
                            SUM(event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed'))
                     FROM ward_audit WHERE proposal_id = ?1",
                    [&id], |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!((intents, terminals), (1, 1));
            }
        }
        Ok(())
    }

    #[test]
    fn historical_recovery_rejects_changed_policy_and_baseline() -> Result<()> {
        for version in [2, 3] {
            for change in ["default-tier", "principal", "baseline"] {
                let temp = tempfile::tempdir()?;
                let home = temp.path();
                let (claim, id) = historical_coherence_claim(home, version, false)?;
                let workspace = home.join("familiars/sage");
                if change == "baseline" {
                    let conn = store::open_store(&home.join("coven.sqlite3"))?;
                    let document = read_pending_proposal_document(&claim)?;
                    let target = if version == 2 {
                        "reviewed/skill.md"
                    } else {
                        document
                            .decision_state
                            .as_ref()
                            .context("applying")?
                            .baseline_snapshot
                            .as_ref()
                            .context("v3 baselines")?
                            .keys()
                            .next()
                            .context("v3 protected baseline")?
                    };
                    crate::threads_gate::advance_surface_baseline_from_bytes(
                        &conn,
                        "sage",
                        &workspace,
                        target,
                        &std::fs::read(workspace.join(target))?,
                    )?;
                } else {
                    let path = workspace.join("ward.toml");
                    let mut config: toml::Value = toml::from_str(&std::fs::read_to_string(&path)?)?;
                    if change == "default-tier" {
                        config
                            .as_table_mut()
                            .context("Ward table")?
                            .insert("default_tier".to_string(), toml::Value::Integer(3));
                    } else {
                        config["principal_key_fingerprint"] =
                            toml::Value::String("different-principal".to_string());
                    }
                    std::fs::write(path, toml::to_string(&config)?)?;
                }
                let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
                assert_eq!(
                    response.status, 409,
                    "v{version} {change}: {}",
                    response.body
                );
                assert!(claim.exists());
                assert_eq!(
                    std::fs::read(workspace.join("reviewed/skill.md"))?,
                    b"before"
                );
                let conn = store::open_store(&home.join("coven.sqlite3"))?;
                assert!(proposal_terminal_event(&conn, &id)?.is_none());
            }
        }
        Ok(())
    }

    #[test]
    fn historical_request_without_apply_proof_requires_renewed_review() -> Result<()> {
        for (decision, request_sidecar) in [
            ("approve", true),
            ("reject", true),
            ("approve", false),
            ("reject", false),
        ] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            seed_warded_familiar(home)?;
            let staged = post_edits(
                home,
                r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
            )?;
            let staged: Value = serde_json::from_str(&staged.body)?;
            let pending = PathBuf::from(staged["pendingPath"].as_str().context("pending")?);
            let document = read_pending_proposal_document(&pending)?;
            let id = document.pending().id.to_string();
            let request: ProposalDecisionRequest = serde_json::from_value(json!({
                "decision": decision,
                "rationale": null,
                "claimedAt": time::OffsetDateTime::now_utc(),
                "expectedRevision": null,
                "revisionRequired": true,
            }))?;
            let conn = store::open_store(&home.join("coven.sqlite3"))?;
            store::WardAuditReservation::acquire(
                &conn,
                &home.join("coven.sqlite3"),
                format!("proposal:{id}:{decision}"),
                if decision == "approve" {
                    "proposal-approval"
                } else {
                    "proposal-rejection"
                },
                proposal_decision_audit_reservation_bytes(&conn, decision)?,
            )?
            .preserve()?;
            drop(conn);
            let claim = pending.with_file_name(format!(
                "{}.{decision}.deciding",
                pending.file_name().context("filename")?.to_string_lossy(),
            ));
            crate::proposal_store::replace_existing(
                &pending,
                &document.serialize_with_decision(request_sidecar.then_some(&request), None)?,
            )?;
            crate::proposal_store::rename_existing(&pending, &claim)?;

            let response = decide_threads_proposal_automatic(home, &id, decision, None)?;
            assert_eq!(response.status, 409, "{}", response.body);
            assert_eq!(
                serde_json::from_str::<Value>(&response.body)?["why"],
                "proposal-decision-review-required"
            );
            assert!(pending.exists());
            assert!(!home.join("pending/quarantine").exists());
            assert!(read_pending_proposal_document(&pending)?
                .decision_request
                .is_none());
            let renewed = decide_threads_proposal(home, &id, decision, Some("{}"))?;
            assert_eq!(renewed.status, 200, "{}", renewed.body);
        }
        Ok(())
    }

    #[test]
    fn historical_request_time_mismatch_is_not_labeled_corruption() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (claim, id) = historical_coherence_claim(home, 3, false)?;
        let mut document = read_pending_proposal_document(&claim)?;
        document
            .decision_request
            .as_mut()
            .context("historical request")?
            .claimed_at += time::Duration::seconds(1);
        crate::proposal_store::replace_existing(
            &claim,
            &document.serialize_with_decision(
                document.decision_request.as_ref(),
                document.decision_state.as_ref(),
            )?,
        )?;
        let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["why"],
            "proposal-decision-review-required"
        );
        assert!(claim.exists());
        assert!(!home.join("pending/quarantine").exists());
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            b"before"
        );
        Ok(())
    }

    #[test]
    fn current_request_cannot_downgrade_to_historical_v2() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (_, id) = stage_scheduled_reviewed_edit(
            home,
            coven_threads_core::ApprovalPath::HumanApproval,
            time::OffsetDateTime::now_utc(),
        )?;
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::ApplyIntentBeforeWrite,
            id.clone(),
        )));
        assert!(decide_threads_proposal(
            home,
            &id,
            "approve",
            Some(&scheduled_decision_body(home, &id, None)?),
        )
        .is_err());
        let claim = find_pending_decision_claim(home, &id, "approve").context("claim")?;
        let mut document = read_pending_proposal_document(&claim)?;
        let applying = document.decision_state.as_mut().context("applying state")?;
        applying.baseline_snapshot = None;
        let origin = TrustedProposalDecisionOrigin::OwnerLocal(coven_threads_core::WriterId::new(
            OWNER_LOCAL_DECISION_ACTOR,
        ));
        assert!(proposal_recovery_version(&origin, applying).is_err());
        crate::proposal_store::replace_existing(
            &claim,
            &document.serialize_with_decision(
                document.decision_request.as_ref(),
                document.decision_state.as_ref(),
            )?,
        )?;
        let response = decide_threads_proposal_automatic(home, &id, "approve", None)?;
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["quarantined"],
            true
        );
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            b"before"
        );
        Ok(())
    }
}

fn persist_stale_approval_request(path: &Path) -> Result<()> {
    let mut value: Value = serde_json::from_slice(&std::fs::read(path)?)?;
    let staged_at = value
        .pointer("/pending/staged_at")
        .cloned()
        .context("scheduled proposal carries staged_at")?;
    let staged_at: time::OffsetDateTime = serde_json::from_value(staged_at)?;
    let revision = proposal_revision(&value)?;
    let request = ProposalDecisionRequest {
        decision: "approve".to_string(),
        rationale: None,
        claimed_at: staged_at + time::Duration::days(1),
        expected_revision: Some(revision),
        revision_required: true,
        expired: false,
        replacement_proposal_id: None,
        replacement_proposal_revision: None,
        decision_actor: Some(OWNER_LOCAL_DECISION_ACTOR.to_string()),
    };
    value
        .as_object_mut()
        .context("scheduled proposal is an object")?
        .insert(
            "decisionRequest".to_string(),
            serde_json::to_value(request)?,
        );
    std::fs::write(path, serde_json::to_vec_pretty(&value)?)?;
    Ok(())
}

fn assert_proposal_expired_without_apply(home: &Path, proposal_id: &str) -> Result<()> {
    assert_eq!(
        std::fs::read_to_string(home.join("familiars/sage/reviewed/skill.md"))?,
        "before",
        "terminal expiry must not apply the stale proposal"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let decision: String = conn.query_row(
        "SELECT decision FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
        [proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(decision, "expired");
    let approved: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_approved'",
        [proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(approved, 0);
    Ok(())
}

mod threads_authority_decoding {
    use super::*;

    fn exercise(source: &str, applying: bool, directory: bool) -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let now = time::OffsetDateTime::now_utc();
        let path = if applying {
            coven_threads_core::ApprovalPath::HumanApproval
        } else {
            coven_threads_core::ApprovalPath::FamiliarCoherence {
                veto: coven_threads_core::VetoWindow::new(
                    std::time::Duration::from_secs(3600),
                    std::time::Duration::ZERO,
                ),
            }
        };
        let (pending, id) = stage_scheduled_reviewed_edit(home, path, now)?;
        if !applying {
            assert_eq!(process_due_threads_proposals(home)?, 0);
        }
        let body = scheduled_decision_body(home, &id, None)?;
        set_proposal_decision_failpoint(Some((
            if applying {
                ProposalDecisionFailpoint::ApplyBeforeAudit
            } else {
                ProposalDecisionFailpoint::ClaimBeforeValidation
            },
            id.clone(),
        )));
        assert!(decide_threads_proposal(
            home,
            &id,
            if applying { "approve" } else { "reject" },
            Some(&body)
        )
        .is_err());
        let original = find_any_pending_decision_claim(home, &id)
            .map(|(path, _)| path)
            .unwrap_or(pending);
        let evidence = std::fs::read(&original)?;
        let authority = match source {
            "ward" => home.join("familiars/sage/ward.toml"),
            "registry" => home.join("familiars.toml"),
            "backup" => {
                let path = home.join("familiars/sage/ward.toml.v01.bak");
                std::fs::write(&path, b"")?;
                path
            }
            _ => unreachable!(),
        };
        let backup = authority.with_extension("read-test-backup");
        std::fs::rename(&authority, &backup)?;
        if directory {
            std::fs::create_dir(&authority)?;
        } else {
            std::fs::write(&authority, [0xff, 0xfe])?;
            assert!(std::fs::metadata(&authority)?.is_file());
        }
        let completed = process_due_threads_proposals(home)?;
        assert_eq!(
            completed,
            usize::from(!applying && !directory),
            "{source}, applying={applying}, directory={directory}"
        );
        if directory {
            let (claim, _) =
                find_any_pending_decision_claim(home, &id).context("read failure retains claim")?;
            assert_eq!(std::fs::read(claim)?, evidence);
            assert!(!home.join("pending/quarantine").exists());
        } else if applying {
            assert!(
                find_any_pending_decision_claim(home, &id).is_none(),
                "{source}: invalid bytes must quarantine applied evidence"
            );
            let quarantine = std::fs::read_dir(home.join("pending/quarantine"))?
                .collect::<std::io::Result<Vec<_>>>()?;
            assert_eq!(quarantine.len(), 1);
            assert_eq!(std::fs::read(quarantine[0].path())?, evidence);
        } else {
            assert!(!original.exists());
            assert!(find_any_pending_decision_claim(home, &id).is_none());
        }
        let conn = store::open_store(&store_path(home))?;
        if applying || directory {
            assert!(proposal_terminal_event(&conn, &id)?.is_none());
        } else {
            let terminal = proposal_terminal_event(&conn, &id)?.context("typed rejection")?;
            assert_eq!(terminal.event_type, "proposal_rejected");
            let (decision, detail): (String, String) = conn.query_row(
                "SELECT decision, detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
                [&id], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(decision, "revalidation_failed");
            let close: coven_threads_core::ProposalWindowCloseAuditDetail =
                serde_json::from_str(&detail)?;
            assert_eq!(
                close.reason,
                coven_threads_core::WindowCloseReason::RevalidationFailed
            );
            assert_eq!(close.replay_hash_matched, Some(false));
        }
        assert_eq!(
            std::fs::read(home.join("familiars/sage/reviewed/skill.md"))?,
            if applying {
                b"after".as_slice()
            } else {
                b"before".as_slice()
            }
        );
        drop(conn);
        if directory {
            std::fs::remove_dir(&authority)?;
        } else {
            std::fs::remove_file(&authority)?;
        }
        std::fs::rename(backup, authority)?;
        if !directory {
            assert_eq!(process_due_threads_proposals(home)?, 0);
        }
        Ok(())
    }

    #[test]
    fn invalid_utf8_authority_closes_opened_unapplied_windows() -> Result<()> {
        for source in ["ward", "registry", "backup"] {
            exercise(source, false, false)?;
        }
        Ok(())
    }

    #[test]
    fn invalid_utf8_authority_quarantines_applying_evidence() -> Result<()> {
        for source in ["ward", "registry", "backup"] {
            exercise(source, true, false)?;
        }
        Ok(())
    }

    #[test]
    fn authority_directory_read_errors_remain_retriable() -> Result<()> {
        for source in ["ward", "registry", "backup"] {
            for applying in [false, true] {
                exercise(source, applying, true)?;
            }
        }
        Ok(())
    }
}

mod threads_submission_recovery {
    use super::*;

    struct InterruptedSubmission {
        path: PathBuf,
        id: String,
        body: Vec<u8>,
        token: String,
        purpose: String,
        reserved_bytes: i64,
        target_before: Vec<u8>,
    }

    impl InterruptedSubmission {
        fn stage(home: &Path) -> Result<Self> {
            seed_scheduled_identity_predicate_familiar(home)?;
            crate::threads_gate::fail_next_scheduled_submission_after_publish(home);
            let error = post_edits(
                home,
                r#"{"edits":[{"target":"TOOLS.md","contents":"Synthetic tools after\n"}],"principalKeyFingerprint":"fpr-val"}"#,
            )
            .expect_err("publication must reach the post-publish interruption");
            assert!(error
                .to_string()
                .contains("after scheduled proposal publication"));
            Self::capture(home)
        }

        fn capture(home: &Path) -> Result<Self> {
            let target_before = std::fs::read(home.join("familiars/sage/TOOLS.md"))?;
            let conn = store::open_store(&store_path(home))?;
            let (token, purpose, reserved_bytes): (String, String, i64) = conn.query_row(
                "SELECT token, purpose, reserved_bytes FROM coven_ward_audit_reservations
                 WHERE purpose LIKE ?1",
                [format!(
                    "{}%",
                    crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
                )],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let binding = crate::threads_gate::parse_scheduled_submission_recovery(&purpose)?
                .context("publication binding")?;
            let id = binding.proposal_id().to_string();
            let path = find_pending_proposal(home, Uuid::parse_str(&id)?)?
                .context("published pending file")?;
            let body = std::fs::read(&path)?;
            let document = ProposalEnvelopeDocument::parse_preflighted(&body)?;
            assert!(document.identity_evidence.is_some());
            assert_eq!(document.pending().id.0.to_string(), id);
            Ok(Self {
                path,
                id,
                body,
                token,
                purpose,
                reserved_bytes,
                target_before,
            })
        }

        fn reservation(&self, home: &Path) -> Result<Option<(String, i64)>> {
            use rusqlite::OptionalExtension;
            let conn = store::open_store(&store_path(home))?;
            conn.query_row(
                "SELECT purpose, reserved_bytes FROM coven_ward_audit_reservations WHERE token = ?1",
                [&self.token],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().context("reading submission reservation")
        }

        fn receipts(&self, home: &Path) -> Result<i64> {
            let conn = store::open_store(&store_path(home))?;
            conn.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
                [&self.id],
                |row| row.get(0),
            ).context("counting submission receipts")
        }

        fn assert_unapplied(&self, home: &Path) -> Result<()> {
            let conn = store::open_store(&store_path(home))?;
            assert!(proposal_terminal_event(&conn, &self.id)?.is_none());
            assert!(load_proposal_apply_intent(&conn, &self.id)?.is_none());
            assert_eq!(
                std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
                self.target_before
            );
            Ok(())
        }

        fn assert_recovered_once(&self, home: &Path) -> Result<()> {
            assert!(reconcile_scheduled_submission_reservations(home)?
                .paths
                .is_empty());
            assert!(reconcile_scheduled_submission_reservations(home)?
                .proposal_ids
                .is_empty());
            assert_eq!(self.receipts(home)?, 1);
            assert!(self.reservation(home)?.is_none());
            assert_eq!(process_due_threads_proposals(home)?, 0);
            assert_eq!(process_due_threads_proposals(home)?, 0);
            assert_eq!(self.receipts(home)?, 1);
            assert_eq!(std::fs::read(&self.path)?, self.body);
            self.assert_unapplied(home)
        }
    }

    #[test]
    fn blocked_receipt_does_not_starve_due_work_or_terminal_cleanup() -> Result<()> {
        for failure in ["append", "read", "parse"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            seed_retired_ward_familiar(home, accepted_retired_ward())?;
            migrate_retired_ward(home)?;
            let now = time::OffsetDateTime::now_utc();
            let (due_id, terminal_id, terminal_claim, staged) =
                crate::threads_clock::with_test_time(home, now, || -> Result<_> {
                    let due = post_edits(
                        home,
                        r#"{"edits":[{"target":"HEARTBEAT.md","contents":"independent heartbeat\n"}]}"#,
                    )?;
                    assert_eq!(due.status, 202, "{}", due.body);
                    let due: Value = serde_json::from_str(&due.body)?;
                    let due_id = due["proposalId"].as_str().context("due id")?.to_string();
                    let terminal = post_edits(
                        home,
                        r#"{"edits":[{"target":"TOOLS.md","contents":"rejected tools\n"}]}"#,
                    )?;
                    assert_eq!(terminal.status, 202, "{}", terminal.body);
                    let terminal: Value = serde_json::from_str(&terminal.body)?;
                    let terminal_id = terminal["proposalId"]
                        .as_str()
                        .context("terminal id")?
                        .to_string();
                    set_proposal_decision_failpoint(Some((
                        ProposalDecisionFailpoint::AuditBeforeCleanup,
                        terminal_id.clone(),
                    )));
                    let body = scheduled_decision_body(home, &terminal_id, None)?;
                    assert!(
                        decide_threads_proposal(home, &terminal_id, "reject", Some(&body)).is_err()
                    );
                    let terminal_claim = find_pending_decision_claim(home, &terminal_id, "reject")
                        .context("terminal cleanup claim")?;
                    crate::threads_gate::fail_next_scheduled_submission_after_publish(home);
                    assert!(post_edits(
                        home,
                        r#"{"edits":[{"target":"TOOLS.md","contents":"recovered tools\n"}]}"#
                    )
                    .is_err());
                    Ok((
                        due_id,
                        terminal_id,
                        terminal_claim,
                        InterruptedSubmission::capture(home)?,
                    ))
                })?;
            let conn = store::open_store(&store_path(home))?;
            let backup = staged.path.with_extension("recovery-backup");
            match failure {
                "append" => {
                    conn.execute("UPDATE coven_ward_audit_reservations SET reserved_bytes = 1 WHERE token = ?1", [&staged.token])?;
                }
                "read" => {
                    std::fs::rename(&staged.path, &backup)?;
                    std::fs::create_dir(&staged.path)?;
                }
                "parse" => {
                    let mut value: Value = serde_json::from_slice(&staged.body)?;
                    value["schema"] = json!("unsupported");
                    let raw = serde_json::to_vec_pretty(&value)?;
                    crate::proposal_store::replace_existing(&staged.path, &raw)?;
                    let prefix = crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX;
                    let mut binding: Value = serde_json::from_str(
                        staged.purpose.strip_prefix(prefix).context("binding")?,
                    )?;
                    binding["bodySha256"] = json!(hex_string(&Sha256::digest(&raw)));
                    conn.execute(
                        "UPDATE coven_ward_audit_reservations SET purpose = ?2 WHERE token = ?1",
                        rusqlite::params![
                            &staged.token,
                            format!("{prefix}{}", serde_json::to_string(&binding)?)
                        ],
                    )?;
                }
                _ => unreachable!(),
            }
            drop(conn);
            let bound = staged
                .reservation(home)?
                .context("failed publication reservation")?;
            let evidence = std::fs::read(if failure == "read" {
                &backup
            } else {
                &staged.path
            })?;
            let expected_cursor = scheduler_candidate_batch(home)?
                .last()
                .context("candidate batch")?
                .0
                .clone();
            crate::threads_clock::with_test_time(
                home,
                now + time::Duration::hours(2),
                || -> Result<()> {
                    assert_eq!(
                        process_due_threads_proposals(home)?,
                        2,
                        "{failure}: unrelated due work and terminal cleanup must progress"
                    );
                    assert!(!terminal_claim.exists());
                    assert_eq!(
                        std::fs::read(home.join("familiars/sage/HEARTBEAT.md"))?,
                        b"independent heartbeat\n"
                    );
                    assert_eq!(read_scheduler_cursor(home), Some(expected_cursor.clone()));
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    assert_eq!(
                        read_scheduler_cursor(home).as_deref(),
                        staged.path.file_name().and_then(|name| name.to_str())
                    );
                    assert_eq!(staged.receipts(home)?, 0);
                    assert_eq!(staged.reservation(home)?.as_ref(), Some(&bound));
                    assert_eq!(
                        std::fs::read(if failure == "read" {
                            &backup
                        } else {
                            &staged.path
                        })?,
                        evidence
                    );
                    assert!(!home.join("pending/quarantine").exists());
                    staged.assert_unapplied(home)?;
                    let error = decide_threads_proposal_automatic(home, &staged.id, "reject", None)
                        .expect_err("direct decision must report blocked reconstruction");
                    assert!(format!("{error:#}").contains("submission"), "{error:#}");
                    assert_eq!(staged.reservation(home)?.as_ref(), Some(&bound));
                    assert!(!home.join("pending/quarantine").exists());
                    Ok(())
                },
            )?;
            if failure == "read" {
                std::fs::remove_dir(&staged.path)?;
                std::fs::rename(backup, &staged.path)?;
            } else {
                crate::proposal_store::replace_existing(&staged.path, &staged.body)?;
            }
            let conn = store::open_store(&store_path(home))?;
            conn.execute("UPDATE coven_ward_audit_reservations SET purpose = ?2, reserved_bytes = ?3 WHERE token = ?1",
                rusqlite::params![&staged.token, &staged.purpose, staged.reserved_bytes])?;
            drop(conn);
            reconcile_scheduled_submission_reservations(home)?;
            assert_eq!(staged.receipts(home)?, 1);
            assert!(staged.reservation(home)?.is_none());
            assert_eq!(std::fs::read(&staged.path)?, staged.body);
            crate::threads_clock::with_test_time(
                home,
                now + time::Duration::hours(2),
                || -> Result<()> {
                    assert_eq!(process_due_threads_proposals(home)?, 1);
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                    Ok(())
                },
            )?;
            assert_eq!(staged.receipts(home)?, 1);
            let conn = store::open_store(&store_path(home))?;
            for id in [&due_id, &terminal_id, &staged.id] {
                let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')", [id], |row| row.get(0))?;
                assert_eq!(count, 1);
            }
        }
        Ok(())
    }

    #[test]
    fn global_store_failure_is_not_a_deferred_publication() -> Result<()> {
        for failure in ["readonly", "schema"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged = InterruptedSubmission::stage(home)?;
            let db = store_path(home);
            let conn = store::open_store(&db)?;
            if failure == "readonly" {
                conn.execute_batch("PRAGMA query_only = ON")?;
            } else {
                conn.execute_batch(
                    "ALTER TABLE coven_ward_audit_reservations RENAME TO unavailable_reservations",
                )?;
            }
            let error =
                reconcile_scheduled_submission_reservations_with_conn(home, &db, &conn, None)
                    .expect_err("global store failure must propagate");
            assert!(
                error.chain().any(|cause| cause.is::<rusqlite::Error>()),
                "{error:#}"
            );
            if failure == "readonly" {
                conn.execute_batch("PRAGMA query_only = OFF")?;
            } else {
                conn.execute_batch(
                    "ALTER TABLE unavailable_reservations RENAME TO coven_ward_audit_reservations",
                )?;
            }
            drop(conn);
            assert_eq!(
                staged.reservation(home)?,
                Some((staged.purpose.clone(), staged.reserved_bytes))
            );
            assert_eq!(std::fs::read(&staged.path)?, staged.body);
            staged.assert_recovered_once(home)?;
        }
        Ok(())
    }

    #[test]
    fn unreadable_publication_is_logged_and_retained_for_retry() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let staged = InterruptedSubmission::stage(home)?;
        let backup = staged.path.with_extension("unreadable-backup");
        std::fs::rename(&staged.path, &backup)?;
        std::fs::create_dir(&staged.path)?;
        let deferred = reconcile_scheduled_submission_reservations(home)?;
        assert!(deferred.paths.contains(&staged.path));
        assert!(deferred
            .proposal_ids
            .contains(&Uuid::parse_str(&staged.id)?));
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!home.join("pending/quarantine").exists());
        assert_eq!(staged.receipts(home)?, 0);
        assert_eq!(
            staged.reservation(home)?,
            Some((staged.purpose.clone(), staged.reserved_bytes))
        );
        assert_eq!(std::fs::read(&backup)?, staged.body);
        let log_path = crate::daemon::daemon_recovery_log_path(home);
        assert!(
            log_path.exists(),
            "submission recovery must diagnose the unreadable pending file"
        );
        let log = std::fs::read_to_string(log_path)?;
        assert!(log.contains("submission recovery read failed"), "{log}");
        assert!(
            log.contains(&staged.token) && log.contains("retained for retry"),
            "{log}"
        );
        std::fs::remove_dir(&staged.path)?;
        std::fs::rename(backup, &staged.path)?;
        staged.assert_recovered_once(home)
    }

    #[test]
    fn corrupt_matching_binding_still_requires_canonical_envelope_and_diagnostic() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let staged = InterruptedSubmission::stage(home)?;
        let mut value: Value = serde_json::from_slice(&staged.body)?;
        value["schema"] = json!("unsupported");
        let corrupt = serde_json::to_vec_pretty(&value)?;
        validate_proposal_envelope_preflight(&corrupt)?;
        assert!(ProposalEnvelopeDocument::parse_preflighted(&corrupt).is_err());
        crate::proposal_store::replace_existing(&staged.path, &corrupt)?;
        let prefix = crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX;
        let mut binding: Value = serde_json::from_str(
            staged
                .purpose
                .strip_prefix(prefix)
                .context("binding prefix")?,
        )?;
        // Corrupt even the mutable binding: a matching digest cannot replace typed validation.
        binding["bodySha256"] = json!(hex_string(&Sha256::digest(&corrupt)));
        let purpose = format!("{prefix}{}", serde_json::to_string(&binding)?);
        let conn = store::open_store(&store_path(home))?;
        conn.execute(
            "UPDATE coven_ward_audit_reservations SET purpose = ?2 WHERE token = ?1",
            rusqlite::params![&staged.token, &purpose],
        )?;
        drop(conn);
        let deferred = reconcile_scheduled_submission_reservations(home)?;
        assert!(deferred.paths.contains(&staged.path));
        assert!(deferred
            .proposal_ids
            .contains(&Uuid::parse_str(&staged.id)?));
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert!(!home.join("pending/quarantine").exists());
        assert_eq!(staged.receipts(home)?, 0);
        assert_eq!(
            staged.reservation(home)?,
            Some((purpose, staged.reserved_bytes))
        );
        assert_eq!(std::fs::read(&staged.path)?, corrupt);
        staged.assert_unapplied(home)?;
        let log_path = crate::daemon::daemon_recovery_log_path(home);
        assert!(
            log_path.exists(),
            "submission recovery must diagnose typed-envelope failure"
        );
        let log = std::fs::read_to_string(log_path)?;
        assert!(log.contains("submission recovery parse failed"), "{log}");
        assert!(
            log.contains(&staged.token) && log.contains("retained for retry"),
            "{log}"
        );
        crate::proposal_store::replace_existing(&staged.path, &staged.body)?;
        let conn = store::open_store(&store_path(home))?;
        conn.execute(
            "UPDATE coven_ward_audit_reservations SET purpose = ?2 WHERE token = ?1",
            rusqlite::params![&staged.token, &staged.purpose],
        )?;
        drop(conn);
        staged.assert_recovered_once(home)
    }

    #[test]
    fn changed_body_cannot_reconstruct_a_receipt_at_either_entry() -> Result<()> {
        for scheduler in [false, true] {
            for change in ["whitespace", "classification", "identity"] {
                let temp = tempfile::tempdir()?;
                let home = temp.path();
                let staged = InterruptedSubmission::stage(home)?;
                let mut value: Value = serde_json::from_slice(&staged.body)?;
                match change {
                    "classification" => {
                        value["classification"]["approval_path"] =
                            json!({"kind": "human_approval_with_rationale"})
                    }
                    "identity" => value["identityEvidence"] = json!(vec![0_u8; 32]),
                    "whitespace" => {}
                    _ => unreachable!(),
                }
                let mut changed = serde_json::to_vec_pretty(&value)?;
                changed.push(b'\n');
                assert_ne!(changed, staged.body);
                ProposalEnvelopeDocument::parse_preflighted(&changed)?;
                crate::proposal_store::replace_existing(&staged.path, &changed)?;
                if scheduler {
                    assert_eq!(process_due_threads_proposals(home)?, 0);
                } else {
                    let response =
                        decide_threads_proposal_automatic(home, &staged.id, "reject", None)?;
                    assert_eq!(response.status, 409, "{}", response.body);
                    assert_eq!(
                        serde_json::from_str::<Value>(&response.body)?["quarantined"],
                        true
                    );
                }
                assert_eq!(process_due_threads_proposals(home)?, 0);
                assert_eq!(staged.receipts(home)?, 0);
                staged.assert_unapplied(home)?;
                let quarantine = std::fs::read_dir(home.join("pending/quarantine"))?
                    .collect::<std::io::Result<Vec<_>>>()?;
                assert_eq!(quarantine.len(), 1);
                let retained = std::fs::read(quarantine[0].path())?;
                if scheduler {
                    assert_eq!(retained, changed);
                } else {
                    let mut retained: Value = serde_json::from_slice(&retained)?;
                    let request = retained
                        .as_object_mut()
                        .context("retained envelope")?
                        .remove("decisionRequest")
                        .context("new decision request")?;
                    assert_eq!(request["decision"], "reject");
                    assert_eq!(retained, value);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn capacity_and_append_refusal_preserve_binding_for_retry() -> Result<()> {
        for refusal in ["admission", "append"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged = InterruptedSubmission::stage(home)?;
            let conn = store::open_store(&store_path(home))?;
            let limit: i64 = conn.query_row(
                "SELECT limit_bytes FROM coven_ward_audit_capacity WHERE singleton = 1",
                [],
                |row| row.get(0),
            )?;
            let reserved = if refusal == "admission" {
                conn.execute(                    "UPDATE coven_ward_audit_capacity SET limit_bytes = MAX(1, used_bytes) WHERE singleton = 1", [])?;
                staged.reserved_bytes
            } else {
                conn.execute(
                    "UPDATE coven_ward_audit_reservations SET reserved_bytes = 1 WHERE token = ?1",
                    [&staged.token],
                )?;
                1
            };
            drop(conn);
            let deferred = reconcile_scheduled_submission_reservations(home)?;
            assert!(deferred.paths.contains(&staged.path));
            assert!(deferred
                .proposal_ids
                .contains(&Uuid::parse_str(&staged.id)?));
            let db = store_path(home);
            let conn = store::open_store(&db)?;
            let error = reconcile_scheduled_submission_reservations_with_conn(
                home,
                &db,
                &conn,
                Some(Uuid::parse_str(&staged.id)?),
            )
            .expect_err("single-proposal recovery must refuse insufficient capacity");
            drop(conn);
            if refusal == "admission" {
                assert!(
                    store::ward_audit_capacity_failure(&error).is_some(),
                    "{error:#}"
                );
            } else {
                assert!(
                    format!("{error:#}").contains("Ward audit reservation is exhausted"),
                    "{error:#}"
                );
            }
            assert_eq!(
                staged.reservation(home)?,
                Some((staged.purpose.clone(), reserved))
            );
            assert_eq!(staged.receipts(home)?, 0);
            assert_eq!(std::fs::read(&staged.path)?, staged.body);
            staged.assert_unapplied(home)?;
            let conn = store::open_store(&store_path(home))?;
            conn.execute(
                "UPDATE coven_ward_audit_capacity SET limit_bytes = ?1 WHERE singleton = 1",
                [limit],
            )?;
            conn.execute(
                "UPDATE coven_ward_audit_reservations SET reserved_bytes = ?2 WHERE token = ?1",
                rusqlite::params![&staged.token, staged.reserved_bytes],
            )?;
            drop(conn);
            staged.assert_recovered_once(home)?;
        }
        Ok(())
    }

    #[test]
    fn existing_receipts_remain_subject_to_the_original_gate() -> Result<()> {
        for existing in ["complete", "duplicate", "misbound"] {
            let temp = tempfile::tempdir()?;
            let home = temp.path();
            let staged = InterruptedSubmission::stage(home)?;
            let document = ProposalEnvelopeDocument::parse_preflighted(&staged.body)?;
            let scheduled = document.scheduled().context("scheduled envelope")?;
            let binding =
                crate::threads_gate::parse_scheduled_submission_recovery(&staged.purpose)?
                    .context("binding")?;
            let conn = store::open_store(&store_path(home))?;
            for _ in 0..if existing == "duplicate" { 2 } else { 1 } {
                crate::threads_gate::append_scheduled_submission_audit(
                    &conn,
                    scheduled,
                    if existing == "misbound" {
                        Some([0; 32])
                    } else {
                        document.identity_evidence
                    },
                    document.auto_regression_evidence,
                    binding.familiar_id(),
                    binding.weave_hash(),
                    None,
                )?;
            }
            let receipt_count = staged.receipts(home)?;
            conn.execute(
                "UPDATE coven_ward_audit_reservations SET reserved_bytes = 0 WHERE token = ?1",
                [&staged.token],
            )?;
            drop(conn);
            assert_eq!(process_due_threads_proposals(home)?, 0);
            assert_eq!(process_due_threads_proposals(home)?, 0);
            assert_eq!(staged.receipts(home)?, receipt_count);
            assert!(staged.reservation(home)?.is_none());
            staged.assert_unapplied(home)?;
            if existing == "complete" {
                assert_eq!(std::fs::read(&staged.path)?, staged.body);
                assert!(!home.join("pending/quarantine").exists());
            } else {
                assert!(!staged.path.exists());
                let quarantine = std::fs::read_dir(home.join("pending/quarantine"))?
                    .collect::<std::io::Result<Vec<_>>>()?;
                assert_eq!(quarantine.len(), 1);
                assert_eq!(std::fs::read(quarantine[0].path())?, staged.body);
            }
        }
        Ok(())
    }

    #[test]
    fn reconstructed_current_identity_receipt_still_requires_owner_decision() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let staged = InterruptedSubmission::stage(home)?;
        staged.assert_recovered_once(home)?;
        let document = ProposalEnvelopeDocument::parse_preflighted(&staged.body)?;
        let conn = store::open_store(&store_path(home))?;
        let detail: String = conn.query_row("SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
            [&staged.id], |row| row.get(0))?;
        assert_eq!(
            serde_json::from_str::<Value>(&detail)?["identity_evidence"],
            json!(document.identity_evidence)
        );
        drop(conn);
        let body = scheduled_decision_body(home, &staged.id, None)?;
        let response = decide_threads_proposal(home, &staged.id, "approve", Some(&body))?;
        assert_eq!(response.status, 200, "{}", response.body);
        assert_eq!(process_due_threads_proposals(home)?, 0);
        assert_eq!(staged.receipts(home)?, 1);
        assert_eq!(
            std::fs::read(home.join("familiars/sage/TOOLS.md"))?,
            b"Synthetic tools after\n"
        );
        Ok(())
    }
}

/// Builds the request body for a bound `input`/`kill` operation. `input`
/// requires the pre-existing `data` string alongside the proof; `kill`
/// requires only the proof (its unbound body has always been empty).
fn bound_operation_body(route: &str, binding: &Value) -> String {
    match route {
        "input" => json!({ "data": "hello", "executionBinding": binding }).to_string(),
        "kill" => json!({ "executionBinding": binding }).to_string(),
        other => panic!("unknown bound operation route: {other}"),
    }
}

fn post_bound_operation(
    coven_home: &Path,
    session_id: &str,
    route: &str,
    body: &str,
) -> anyhow::Result<ApiResponse> {
    handle_request_with_body(
        "POST",
        &format!("/sessions/{session_id}/{route}"),
        coven_home,
        None,
        Some(body),
    )
}

/// A `root_binding` fixture whose `expiresAt` is already in the past —
/// still syntactically valid, but elapsed.
fn expired_root_binding(familiar_id: &str) -> Value {
    let mut binding = root_binding(familiar_id);
    binding["expiresAt"] = json!("2020-01-01T00:00:00Z");
    binding
}

struct CapacityObservingRuntime {
    payloads: std::cell::RefCell<Vec<Value>>,
}

impl SessionRuntime for CapacityObservingRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        self.payloads.borrow_mut().push(payload.clone());
        Some(Ok(true))
    }
}

fn adopted_input_body(binding: Value, key: &str, request_digest: &str) -> Value {
    json!({
        "data": "hello",
        "executionBinding": binding,
        "requestAdoption": request_adoption(key, request_digest),
    })
}

fn post_adopted_input(
    coven_home: &Path,
    session_id: &str,
    body: &Value,
    runtime: &dyn SessionRuntime,
) -> anyhow::Result<ApiResponse> {
    handle_request_with_runtime(
        "POST",
        &format!("/api/v1/sessions/{session_id}/adopted-input"),
        coven_home,
        None,
        Some(&body.to_string()),
        runtime,
    )
}

fn assert_adopted_input_response(
    response: &ApiResponse,
    status: u16,
    replayed: bool,
) -> anyhow::Result<()> {
    assert_eq!(response.status, status, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?,
        json!({
            "adopted": true,
            "replayed": replayed,
            "delivery": "not_asserted",
        }),
        "{}",
        response.body
    );
    Ok(())
}

fn input_ledger_counts(coven_home: &Path, session_id: &str) -> anyhow::Result<(i64, i64, i64)> {
    let conn = store::open_store(&store_path(coven_home))?;
    Ok((
        conn.query_row(
            "SELECT COUNT(*) FROM request_adoptions
             WHERE operation = 'input' AND session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?,
        conn.query_row(
            "SELECT COUNT(*) FROM events
             WHERE kind = 'input' AND session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?,
        conn.query_row(
            "SELECT COUNT(*) FROM session_input_leases WHERE session_id = ?1",
            [session_id],
            |row| row.get(0),
        )?,
    ))
}

struct AdoptedInputRuntime {
    inputs: std::sync::atomic::AtomicUsize,
    payloads: Mutex<Vec<Value>>,
    capacity_payloads: Mutex<Vec<Value>>,
    capacity_allowed: bool,
    failure: Option<String>,
    write_during_runtime: Option<PathBuf>,
}

impl Default for AdoptedInputRuntime {
    fn default() -> Self {
        Self {
            inputs: std::sync::atomic::AtomicUsize::new(0),
            payloads: Mutex::new(Vec::new()),
            capacity_payloads: Mutex::new(Vec::new()),
            capacity_allowed: true,
            failure: None,
            write_during_runtime: None,
        }
    }
}

impl AdoptedInputRuntime {
    fn input_count(&self) -> usize {
        self.inputs.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl SessionRuntime for AdoptedInputRuntime {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        self.inputs
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.payloads
            .lock()
            .expect("payload lock")
            .push(payload.clone());
        if let Some(coven_home) = self.write_during_runtime.as_ref() {
            let conn = store::open_store(&store_path(coven_home))?;
            conn.execute(
                "UPDATE sessions SET updated_at = updated_at WHERE id = ?1",
                [session_id],
            )?;
        }
        if let Some(message) = self.failure.as_ref() {
            anyhow::bail!("{message}");
        }
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn can_record_session_event(
        &self,
        _session_id: &str,
        _kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        self.capacity_payloads
            .lock()
            .expect("capacity payload lock")
            .push(payload.clone());
        Some(Ok(self.capacity_allowed))
    }
}

/// Adopted input runs no runtime, no ledger write, and never acquires
/// the adoption gate lock directory when the request is rejected before
/// admission — proving a structural failure (O2, O3, or `data`) never
/// reaches the mutable side of the route (issue #728 Task 6, §4).
fn assert_no_adopted_input_side_effects(
    coven_home: &Path,
    session_id: &str,
    runtime: &RecordingRuntime,
) -> anyhow::Result<()> {
    assert!(
        runtime.input_payloads.borrow().is_empty(),
        "structural rejection must never reach the runtime"
    );
    assert_eq!(
        input_ledger_counts(coven_home, session_id)?,
        (0, 0, 0),
        "structural rejection must never write an adoption/event/lease row"
    );
    assert!(
        !coven_home.join("request-adoption-locks").exists(),
        "structural rejection must never acquire the adoption gate"
    );
    Ok(())
}
