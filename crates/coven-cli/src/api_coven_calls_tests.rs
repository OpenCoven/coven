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
