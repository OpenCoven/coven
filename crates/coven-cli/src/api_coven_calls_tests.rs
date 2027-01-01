// Coven Calls lifecycle through the API (#1914): what a reader is shown, the
// filters, and the request paths that end a session.

fn call_to(home: &Path, session_id: &str) -> Result<String> {
    crate::coven_calls::emit_running(home, "nova", "sage", "Research this", Some(session_id))
}

fn get_json(home: &Path, path: &str) -> Result<Value> {
    let response = handle_request("GET", path, home, None)?;
    anyhow::ensure!(response.status == 200, "GET {path}: {}", response.body);
    Ok(serde_json::from_str(&response.body)?)
}

fn stored_call(home: &Path, call_id: &str) -> Result<crate::coven_calls::CovenCallRecord> {
    crate::coven_calls::load_calls(home)?
        .into_iter()
        .find(|call| call.id == call_id)
        .context("call is in the ledger")
}

#[test]
fn list_and_detail_report_a_stale_running_record_with_its_sessions_outcome() -> Result<()> {
    let temp = tempfile::tempdir()?;
    insert_test_session_with_status(temp.path(), "sess-done", "completed")?;
    let call_id = call_to(temp.path(), "sess-done")?;

    let list = get_json(temp.path(), "/api/v1/coven-calls")?;
    let detail = get_json(temp.path(), &format!("/api/v1/coven-calls/{call_id}"))?;

    for call in [&list["calls"][0], &detail["call"]] {
        assert_eq!(call["status"], "completed", "{call}");
        assert_eq!(call["endedAt"], "2026-04-27T10:00:00Z", "{call}");
        assert_eq!(call["statusSource"], "session", "{call}");
    }
    assert_eq!(stored_call(temp.path(), &call_id)?.status, "running");
    Ok(())
}

/// A client cannot tell from a filtered list alone whether an older daemon
/// ignored its filter. The marker says the filters and the session check ran.
#[test]
fn list_and_detail_say_which_lifecycle_contract_answered() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let call_id = call_to(temp.path(), "sess-1")?;

    let list = get_json(temp.path(), "/api/v1/coven-calls?sessionId=other")?;
    let detail = get_json(temp.path(), &format!("/api/v1/coven-calls/{call_id}"))?;

    assert_eq!(list["lifecycle"], "coven.calls.lifecycle.v1");
    assert_eq!(detail["lifecycle"], "coven.calls.lifecycle.v1");
    assert_eq!(list["calls"], json!([]));
    Ok(())
}

#[test]
fn a_running_record_with_a_missing_session_is_reported_unknown() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let call_id = call_to(temp.path(), "sess-gone")?;

    let list = get_json(temp.path(), "/api/v1/coven-calls")?;
    let detail = get_json(temp.path(), &format!("/api/v1/coven-calls/{call_id}"))?;

    for call in [&list["calls"][0], &detail["call"]] {
        assert_eq!(call["status"], "unknown", "{call}");
        assert!(call.get("endedAt").is_none(), "{call}");
    }
    Ok(())
}

#[test]
fn list_and_detail_reconcile_calls_without_creating_a_missing_store() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let call_id = call_to(home, "offline-session")?;
    let unlinked_call_id =
        crate::coven_calls::emit_running(home, "nova", "sage", "Unlinked", None)?;
    let closed_call_id =
        crate::coven_calls::emit_running(home, "nova", "sage", "Closed", Some("done-session"))?;
    crate::coven_calls::emit_terminal(
        home,
        &closed_call_id,
        crate::coven_calls::CovenCallStatus::Completed,
        "2026-12-13T10:00:00Z",
        None,
    )?;
    let expected = {
        let conn = store::open_store(&store_path(home))?;
        crate::coven_calls::report_calls(
            home,
            Some(&conn),
            crate::coven_calls::CallFilter::default(),
        )?
    };
    std::fs::remove_file(store_path(home))?;

    let list = get_json(home, "/api/v1/coven-calls")?;
    let detail = get_json(home, &format!("/api/v1/coven-calls/{call_id}"))?;
    let unlinked_detail = get_json(home, &format!("/api/v1/coven-calls/{unlinked_call_id}"))?;

    for call in [&list["calls"][0], &detail["call"]] {
        assert_eq!(call["status"], "unknown", "{call}");
        assert_eq!(call["statusSource"], "session", "{call}");
        assert!(call.get("endedAt").is_none(), "{call}");
    }
    assert_eq!(unlinked_detail["call"]["status"], "running");
    assert!(unlinked_detail["call"].get("statusSource").is_none());
    assert_eq!(list["calls"], serde_json::to_value(expected)?);
    assert!(
        !store_path(home).exists(),
        "offline reads must not create a store"
    );
    Ok(())
}

#[test]
fn closed_calls_remain_readable_when_the_store_cannot_be_opened() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let call_id = crate::coven_calls::emit_running(home, "nova", "sage", "Done", None)?;
    crate::coven_calls::emit_terminal(
        home,
        &call_id,
        crate::coven_calls::CovenCallStatus::Completed,
        "2026-12-13T10:00:00Z",
        None,
    )?;
    std::fs::remove_file(store_path(home))?;
    std::fs::create_dir(store_path(home))?;

    let list = get_json(home, "/api/v1/coven-calls")?;

    assert_eq!(list["calls"][0]["id"], call_id);
    assert_eq!(list["calls"][0]["status"], "completed");
    Ok(())
}

#[test]
fn the_list_filters_by_session_and_by_familiar() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let nova_sage = crate::coven_calls::emit_running(home, "nova", "sage", "A", Some("s 1"))?;
    let sage_cody = crate::coven_calls::emit_running(home, "sage", "cody", "B", Some("s2"))?;
    let nova_cody = crate::coven_calls::emit_running(home, "nova", "cody", "C", Some("s3"))?;
    let ids = |query: &str| -> Result<Vec<String>> {
        let body = get_json(home, &format!("/api/v1/coven-calls?{query}"))?;
        Ok(body["calls"]
            .as_array()
            .context("calls array")?
            .iter()
            .map(|call| call["id"].as_str().unwrap_or_default().to_string())
            .collect())
    };

    assert_eq!(ids("sessionId=s2")?, vec![sage_cody.clone()]);
    assert_eq!(ids("sessionId=s%201")?, vec![nova_sage.clone()], "values are URL-decoded");
    assert_eq!(ids("familiarId=sage")?, vec![nova_sage.clone(), sage_cody]);
    assert_eq!(ids("familiarId=nova&sessionId=s3")?, vec![nova_cody]);
    assert!(ids("familiarId=sage&sessionId=s3")?.is_empty());
    assert!(ids("sessionId=none")?.is_empty());
    Ok(())
}

#[test]
fn killing_a_session_closes_its_call_as_cancelled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    insert_test_session(temp.path(), "session-1")?;
    let call_id = call_to(temp.path(), "session-1")?;

    let response = handle_request("POST", "/sessions/session-1/kill", temp.path(), None)?;

    assert_eq!(response.status, 202, "{}", response.body);
    let call = stored_call(temp.path(), &call_id)?;
    assert_eq!(call.status, "cancelled");
    let conn = store::open_store(&store_path(temp.path()))?;
    let session = store::get_session(&conn, "session-1")?.context("session")?;
    assert_eq!(call.ended_at.as_deref(), Some(session.updated_at.as_str()));
    Ok(())
}

#[test]
fn completing_an_external_session_closes_its_call() -> Result<()> {
    for (exit_code, status) in [(0, "completed"), (3, "failed")] {
        let temp = tempfile::tempdir()?;
        let body = json!({
            "id": "engine-sess",
            "projectRoot": temp.path().to_string_lossy(),
            "harness": "engine",
            "title": "Engine session",
        })
        .to_string();
        let registered = handle_request_with_body(
            "POST",
            "/api/v1/sessions/external",
            temp.path(),
            None,
            Some(&body),
        )?;
        assert_eq!(registered.status, 201, "{}", registered.body);
        let call_id = call_to(temp.path(), "engine-sess")?;

        let completed = handle_request_with_body(
            "POST",
            "/api/v1/sessions/engine-sess/complete",
            temp.path(),
            None,
            Some(&json!({ "exitCode": exit_code }).to_string()),
        )?;

        assert_eq!(completed.status, 200, "{}", completed.body);
        let call = stored_call(temp.path(), &call_id)?;
        assert_eq!(call.status, status, "exit code {exit_code}");
        assert!(call.ended_at.is_some(), "exit code {exit_code}");
    }
    Ok(())
}

/// A harness that is done before the launch request returns: its exit is
/// recorded first, so nothing closes a call written afterwards.
struct EndsDuringLaunch {
    home: std::path::PathBuf,
}

impl EndsDuringLaunch {
    fn end(&self, session_id: &str) -> Result<()> {
        let conn = store::open_store(&store_path(&self.home))?;
        anyhow::ensure!(
            store::update_session_terminal_if_active(
                &conn,
                session_id,
                "completed",
                Some(0),
                "2026-12-06T10:05:00.000Z",
            )?,
            "the launched session is live"
        );
        // The exit found no call to close.
        anyhow::ensure!(!crate::coven_calls::settle_session(
            &self.home, &conn, session_id, None
        )?);
        Ok(())
    }
}

impl SessionRuntime for EndsDuringLaunch {
    fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
        self.end(&launch.id)
    }

    fn launch_adopted_session(
        &self,
        launch: &SessionLaunch,
        _writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> Result<()>,
    ) -> Result<()> {
        ownership_established()?;
        self.end(&launch.id)
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

fn only_stored_call(home: &Path) -> Result<crate::coven_calls::CovenCallRecord> {
    let mut calls = crate::coven_calls::load_calls(home)?;
    anyhow::ensure!(calls.len() == 1, "one call recorded: {calls:?}");
    Ok(calls.remove(0))
}

#[test]
fn a_launch_whose_session_already_ended_records_its_call_closed() -> Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = EndsDuringLaunch {
        home: temp.path().to_path_buf(),
    };
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
    })
    .to_string();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 201, "{}", response.body);
    let call = only_stored_call(temp.path())?;
    assert_eq!(call.status, "completed");
    assert_eq!(call.ended_at.as_deref(), Some("2026-12-06T10:05:00.000Z"));
    Ok(())
}

#[test]
fn an_adopted_launch_whose_session_already_ended_records_its_call_closed() -> Result<()> {
    let temp = tempfile::tempdir()?;
    seed_familiars_toml(temp.path())?;
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let parent_binding = crate::execution_binding::parse(&root_binding("cody"))
        .expect("fixture root binding should parse");
    insert_bound_session(temp.path(), "parent-1", "cody", Some(parent_binding))?;
    let runtime = EndsDuringLaunch {
        home: temp.path().to_path_buf(),
    };
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "cody",
        "executionBinding": child_binding("sage", "parent-1", "graph-1", "node-1", "attempt-1"),
    })
    .to_string();

    let response = post_adopted_bound_body(temp.path(), &body, &runtime)?;

    assert_eq!(response.status, 201, "{}", response.body);
    let call = only_stored_call(temp.path())?;
    assert_eq!(call.status, "completed");
    assert_eq!(call.ended_at.as_deref(), Some("2026-12-06T10:05:00.000Z"));
    Ok(())
}

/// Simulates the #2341 race through the real `POST /sessions/<id>/kill` handler:
/// after the kill event commits, the exit settlement worker wins the SQLite
/// close and stalls right before publishing `cave-coven-calls.json`.
struct ExitSettlesBeforeKillPublishes {
    home: std::path::PathBuf,
    worker: std::sync::Mutex<Option<std::thread::JoinHandle<bool>>>,
    release: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

impl SessionRuntime for ExitSettlesBeforeKillPublishes {
    fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }

    fn with_session_event_boundary(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
        request_adoption_id: Option<&str>,
        action: &mut dyn FnMut() -> SessionEventBoundaryResult,
    ) -> Option<SessionEventBoundaryResult> {
        let result = (|| -> SessionEventBoundaryResult {
            action()?;
            let conn = store::open_store(&store_path(&self.home))
                .map_err(SessionEventBoundaryError::Persistence)?;
            insert_event_with_adoption(
                &conn,
                &self.home,
                session_id,
                kind,
                payload.clone(),
                request_adoption_id,
            )
            .map_err(SessionEventBoundaryError::Persistence)?;
            if kind == "kill" {
                let (committed_tx, committed_rx) = std::sync::mpsc::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let worker_home = self.home.clone();
                let worker_session = session_id.to_string();
                let handle = std::thread::spawn(move || {
                    let worker_conn = store::open_store(&store_path(&worker_home)).unwrap();
                    crate::coven_calls::settle_session_with_refresh_hook(
                        &worker_home,
                        &worker_conn,
                        &worker_session,
                        None,
                        || {
                            committed_tx.send(()).unwrap();
                            release_rx.recv().unwrap();
                        },
                    )
                    .unwrap()
                });
                committed_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .expect("exit settler committed cancellation in SQLite");
                *self.release.lock().unwrap() = Some(release_tx);
                *self.worker.lock().unwrap() = Some(handle);
            }
            Ok(())
        })();
        Some(result)
    }
}

#[test]
fn killing_a_session_reconciles_compatibility_copy_when_exit_settled_first() -> Result<()> {
    let temp = tempfile::tempdir()?;
    insert_test_session(temp.path(), "session-race")?;
    let call_id = call_to(temp.path(), "session-race")?;
    let runtime = ExitSettlesBeforeKillPublishes {
        home: temp.path().to_path_buf(),
        worker: std::sync::Mutex::new(None),
        release: std::sync::Mutex::new(None),
    };

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-race/kill",
        temp.path(),
        None,
        None,
        &runtime,
    )?;
    assert_eq!(response.status, 202, "{}", response.body);

    // Immediately upon HTTP 202 — before the paused exit worker resumes — the
    // compatibility JSON file, SQLite row, revision counters and API all agree.
    let raw_file: Value = serde_json::from_str(&std::fs::read_to_string(
        temp.path().join(crate::coven_calls::CALLS_FILE),
    )?)?;
    let file_call = raw_file["calls"]
        .as_array()
        .context("calls array")?
        .iter()
        .find(|entry| entry["id"] == call_id)
        .context("call present in compatibility file")?;
    let conn = store::open_store(&store_path(temp.path()))?;
    let session = store::get_session(&conn, "session-race")?.context("session")?;
    assert_eq!(session.status, "killed");
    assert_eq!(file_call["status"], "cancelled", "{file_call}");
    assert_eq!(file_call["endedAt"], session.updated_at, "{file_call}");

    let (rev, copied_rev): (i64, i64) = conn.query_row(
        "SELECT revision, copied_revision FROM coven_calls_copy WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(rev, copied_rev, "compatibility copy revision must not lag");

    let api_list = get_json(temp.path(), "/api/v1/coven-calls?sessionId=session-race")?;
    assert_eq!(api_list["calls"][0]["status"], "cancelled", "{api_list}");
    assert!(
        api_list["calls"][0].get("statusSource").is_none(),
        "{api_list}"
    );

    // Unblock the exit worker and verify restart reconciliation sees nothing left.
    let _ = runtime.release.lock().unwrap().take().unwrap().send(());
    let winner_changed = runtime
        .worker
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .join()
        .expect("exit worker joined");
    assert!(winner_changed, "exit worker won the SQLite close");
    assert!(
        crate::coven_calls::reconcile_copy_at_start(temp.path()).is_none(),
        "copy is already current across restart"
    );
    Ok(())
}
