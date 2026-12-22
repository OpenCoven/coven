use super::*;

#[test]
fn travel_profile_generation_embeds_familiar_memory_context_and_readonly_artifact(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let memory_dir = temp_dir.path().join("memory").join("sage");
    std::fs::create_dir_all(&memory_dir)?;
    std::fs::write(
        memory_dir.join("field-notes.md"),
        "# Field notes\n\nSage remembers the travel-mode acceptance criteria.",
    )?;

    let response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;

    assert_eq!(response.status, 201);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    let profile_id = body["profileId"].as_str().unwrap();
    let blob = body["profileBlob"].as_str().unwrap();
    let compressed = base64::engine::general_purpose::STANDARD.decode(blob)?;
    let mut decoder = flate2::read::GzDecoder::new(&compressed[..]);
    let mut decoded = String::new();
    std::io::Read::read_to_string(&mut decoder, &mut decoded)?;
    let profile: serde_json::Value = serde_json::from_str(&decoded)?;
    assert_eq!(
        profile["payload"]["memoryContext"][0]["path"],
        "sage/field-notes.md"
    );
    assert_eq!(
        profile["payload"]["memoryContext"][0]["excerpt"],
        "Sage remembers the travel-mode acceptance criteria."
    );

    let artifact = temp_dir
        .path()
        .join("travel")
        .join("profiles")
        .join(format!("{profile_id}.json.gz"));
    assert!(artifact.exists(), "missing {}", artifact.display());
    assert!(
        artifact.metadata()?.permissions().readonly(),
        "travel profile artifact should be read-only"
    );
    Ok(())
}

#[test]
fn travel_state_reports_stale_profile_before_handoff() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let profile_response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;
    let profile: serde_json::Value = serde_json::from_str(&profile_response.body)?;
    let profile_id = profile["profileId"].as_str().unwrap();
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute(
        "UPDATE travel_profiles SET stale_after = '2020-01-01T00:00:00Z' WHERE id = ?1",
        [profile_id],
    )?;
    drop(conn);

    let response = handle_request(
        "GET",
        &format!("/api/v1/travel/state?clientId=laptop-1&profileId={profile_id}"),
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["state"], "travel_stale");
    assert_eq!(body["profileId"], profile_id);
    assert_eq!(body["profileFreshness"], "stale");
    assert_eq!(body["hubReachable"], false);
    Ok(())
}

#[test]
fn travel_delta_upload_appends_offline_events_to_canonical_event_log() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let profile_response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;
    let profile: serde_json::Value = serde_json::from_str(&profile_response.body)?;
    let response = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas",
        temp_dir.path(),
        None,
        Some(
            &serde_json::json!({
                "profileId": profile["profileId"],
                "sourceHubId": profile["sourceHub"]["hubId"],
                "clientId": "laptop-1",
                "events": [
                    {"id":"local-event-1","kind":"assistant","text":"offline result"}
                ]
            })
            .to_string(),
        ),
    )?;

    assert_eq!(response.status, 202);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    let session_id = body["reconciliationSessionId"].as_str().unwrap();
    let events = handle_request(
        "GET",
        &format!("/api/v1/events?sessionId={session_id}"),
        temp_dir.path(),
        None,
    )?;
    assert_eq!(events.status, 200);
    let events_body: serde_json::Value = serde_json::from_str(&events.body)?;
    assert_eq!(events_body["events"][0]["kind"], "travel.offline_event");
    assert!(events_body["events"][0]["payload_json"]
        .as_str()
        .unwrap()
        .contains("offline result"));
    Ok(())
}

#[test]
fn travel_state_exposes_handoff_states_for_clients() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let initial = handle_request(
        "GET",
        "/api/v1/travel/state?clientId=laptop-1",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(initial.status, 200);
    let body: serde_json::Value = serde_json::from_str(&initial.body)?;
    assert_eq!(body["state"], "hub_active");
    assert_eq!(body["hubReachable"], true);
    assert_eq!(body["pendingDeltaBytes"], 0);

    let profile_response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;
    let profile: serde_json::Value = serde_json::from_str(&profile_response.body)?;
    let pending_delta = serde_json::json!({
        "profileId": profile["profileId"],
        "sourceHubId": profile["sourceHub"]["hubId"],
        "sourceRevision": profile["sourceRevision"],
        "clientId": "laptop-1",
        "events": [{"id":"event-1","kind":"assistant","text":"offline result"}]
    });
    let _ = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas?defer=1",
        temp_dir.path(),
        None,
        Some(&pending_delta.to_string()),
    )?;

    let pending = handle_request(
        "GET",
        "/api/v1/travel/state?clientId=laptop-1",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(pending.status, 200);
    let body: serde_json::Value = serde_json::from_str(&pending.body)?;
    assert_eq!(body["state"], "handoff_pending");
    assert_eq!(body["profileId"], profile["profileId"]);
    assert!(body["pendingDeltaBytes"].as_i64().unwrap() > 0);
    assert_eq!(body["profileFreshness"], "fresh");
    Ok(())
}

#[test]
fn travel_failure_simulation_reconnect_walks_handoff_sync_and_resume_states() -> anyhow::Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let profile_response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;
    let profile: serde_json::Value = serde_json::from_str(&profile_response.body)?;
    let profile_id = profile["profileId"].as_str().unwrap();

    let local = handle_request(
        "GET",
        &format!("/api/v1/travel/state?clientId=laptop-1&profileId={profile_id}"),
        temp_dir.path(),
        None,
    )?;
    let local_body: serde_json::Value = serde_json::from_str(&local.body)?;
    assert_eq!(local_body["state"], "travel_local");
    assert_eq!(local_body["hubReachable"], false);

    let delta = serde_json::json!({
        "profileId": profile["profileId"],
        "sourceHubId": profile["sourceHub"]["hubId"],
        "sourceRevision": profile["sourceRevision"],
        "clientId": "laptop-1",
        "events": [{"id":"event-1","kind":"assistant","text":"offline result"}]
    });
    let handoff = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas?state=handoff_pending",
        temp_dir.path(),
        None,
        Some(&delta.to_string()),
    )?;
    assert_eq!(handoff.status, 202);
    let handoff_body: serde_json::Value = serde_json::from_str(&handoff.body)?;
    assert_eq!(handoff_body["state"], "handoff_pending");

    let syncing = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas?state=syncing_delta",
        temp_dir.path(),
        None,
        Some(&delta.to_string()),
    )?;
    assert_eq!(syncing.status, 202);
    let syncing_body: serde_json::Value = serde_json::from_str(&syncing.body)?;
    assert_eq!(syncing_body["state"], "syncing_delta");

    let syncing_state = handle_request(
        "GET",
        "/api/v1/travel/state?clientId=laptop-1",
        temp_dir.path(),
        None,
    )?;
    let syncing_state_body: serde_json::Value = serde_json::from_str(&syncing_state.body)?;
    assert_eq!(syncing_state_body["state"], "syncing_delta");
    assert_eq!(syncing_state_body["hubReachable"], true);

    let resumed = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas",
        temp_dir.path(),
        None,
        Some(&delta.to_string()),
    )?;
    assert_eq!(resumed.status, 202);
    let resumed_body: serde_json::Value = serde_json::from_str(&resumed.body)?;
    assert_eq!(resumed_body["state"], "hub_resumed");
    Ok(())
}

#[test]
fn input_request_records_session_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello coven"}"#),
    )?;
    let events = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;

    assert_eq!(response.status, 202);
    assert!(response.body.contains(r#""accepted":true"#));
    assert_eq!(events.status, 200);
    assert!(events.body.contains(r#""kind":"input""#));
    assert!(events.body.contains("hello coven"));
    Ok(())
}

#[test]
fn kill_request_marks_session_killed_and_records_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request("POST", "/sessions/session-1/kill", temp_dir.path(), None)?;
    let detail = handle_request("GET", "/sessions/session-1", temp_dir.path(), None)?;
    let events = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;

    assert_eq!(response.status, 202);
    assert!(detail.body.contains(r#""status":"killed""#));
    assert!(events.body.contains(r#""kind":"kill""#));
    Ok(())
}

#[test]
fn input_truncation_episodes_close_at_direct_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    assert_direct_event_truncation_episodes(temp_dir.path(), "sess-input", "input", |runtime| {
        handle_request_with_runtime(
            "POST",
            "/sessions/sess-input/input",
            temp_dir.path(),
            None,
            Some(r#"{ "data": "ls\n" }"#),
            runtime,
        )
    })
}

#[test]
fn kill_truncation_episodes_close_at_direct_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    assert_direct_event_truncation_episodes(temp_dir.path(), "sess-kill", "kill", |runtime| {
        handle_request_with_runtime(
            "POST",
            "/sessions/sess-kill/kill",
            temp_dir.path(),
            None,
            None,
            runtime,
        )
    })
}

#[test]
fn targeted_cast_truncation_episodes_close_at_direct_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    assert_direct_event_truncation_episodes(temp_dir.path(), "sess-cast", "cast", |runtime| {
        handle_request_with_runtime(
            "POST",
            "/cast",
            temp_dir.path(),
            None,
            Some(r#"{ "code": "/handoff", "target": "sess-cast" }"#),
            runtime,
        )
    })
}

#[test]
fn oversized_writer_backed_input_is_rejected_before_send_without_lease_or_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = WriterBackedRuntime::new(crate::event_writer::EventWriter::start_with_capacity(
        temp_dir.path().to_path_buf(),
        crate::event_writer::RESERVED_CRITICAL_BYTES + 1024,
    )?);
    let body = serde_json::to_string(&json!({ "data": "x".repeat(256 * 1024) }))?;

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 413);
    assert!(response.body.contains(r#""code":"input_too_large""#));
    assert!(runtime.inputs.borrow().is_empty());
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    assert!(crate::store::list_events(&conn, "session-1")?.is_empty());
    let lease_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM session_input_leases WHERE session_id = ?1",
        ["session-1"],
        |row| row.get(0),
    )?;
    assert_eq!(lease_count, 0);
    Ok(())
}

#[test]
fn oversized_writer_backed_targeted_cast_is_rejected_without_event_or_writer_side_effect(
) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = WriterBackedRuntime::new(crate::event_writer::EventWriter::start(
        temp_dir.path().to_path_buf(),
    )?);
    let body = serde_json::to_string(&json!({
        "code": "x".repeat(3 * 1024 * 1024),
        "target": "session-1",
    }))?;
    assert!(body.len() < crate::daemon::MAX_SOCKET_BODY_BYTES);

    let response = handle_request_with_runtime(
        "POST",
        "/cast",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 413);
    let response_body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response_body["error"]["code"], "cast_too_large");
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    assert!(crate::store::list_events(&conn, "session-1")?.is_empty());
    let health = runtime.writer.health();
    assert_eq!(health.queued_events, 0);
    assert_eq!(health.committed_events, 0);
    Ok(())
}

#[test]
fn writer_persistence_error_after_send_releases_input_lease_without_fallback_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = WriterBackedRuntime::new(crate::event_writer::EventWriter::start(
        temp_dir.path().to_path_buf(),
    )?);
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    conn.execute_batch(
        "CREATE TRIGGER reject_input_event
         BEFORE INSERT ON events
         WHEN NEW.kind = 'input'
         BEGIN
             SELECT RAISE(ABORT, 'simulated event writer failure');
         END;",
    )?;

    let error = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
        &runtime,
    )
    .expect_err("writer failure must surface without a fallback insertion");

    assert!(error.to_string().contains("event writer commit failed"));
    assert_eq!(runtime.inputs.borrow().as_slice(), ["session-1:hello"]);
    assert!(crate::store::list_events(&conn, "session-1")?.is_empty());
    let lease_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM session_input_leases WHERE session_id = ?1",
        ["session-1"],
        |row| row.get(0),
    )?;
    assert_eq!(lease_count, 0);
    Ok(())
}

#[test]
fn handoff_claim_fails_closed_when_transcript_or_workspace_diverges() -> anyhow::Result<()> {
    let (temp, workspace) = portable_handoff_fixture()?;
    let offered = handle_request_with_body(
        "POST",
        "/sessions/session-1/handoffs",
        temp.path(),
        None,
        Some(&handoff_packet().to_string()),
    )?;
    let offered: Value = serde_json::from_str(&offered.body)?;
    let handoff_id = offered["handoff"]["id"].as_str().unwrap();
    let generation = offered["handoff"]["generation"].as_i64().unwrap();
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    crate::store::insert_json_event(
        &conn,
        "session-1",
        "output",
        &json!({ "data": "new source output" }),
        "2026-08-04T00:00:01Z",
    )?;
    let input = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp.path(),
        None,
        Some(r#"{"data":"new source input"}"#),
    )?;
    assert_eq!(input.status, 202);
    let claimed = handle_request_with_body(
        "POST", &format!("/sessions/session-1/handoffs/{handoff_id}/claim"), temp.path(), None,
        Some(&json!({ "expectedGeneration": generation, "claimant": "device:phone-1", "idempotencyKey": "claim-1", "destinationWorkspace": workspace }).to_string()),
    )?;
    assert_eq!(claimed.status, 200);
    let acknowledged = handle_request_with_body(
        "POST",
        &format!("/sessions/session-1/handoffs/{handoff_id}/ack"),
        temp.path(),
        None,
        Some(r#"{"claimant":"device:phone-1"}"#),
    )?;
    assert_eq!(acknowledged.status, 200);

    let fresh = handle_request_with_body(
        "POST",
        "/sessions/session-1/handoffs",
        temp.path(),
        None,
        Some(&handoff_packet().to_string()),
    )?;
    let fresh: Value = serde_json::from_str(&fresh.body)?;
    let handoff_id = fresh["handoff"]["id"].as_str().unwrap();
    let generation = fresh["handoff"]["generation"].as_i64().unwrap();
    let mut wrong_workspace = workspace;
    wrong_workspace.commit = Some("different".to_string());
    let workspace_conflict = handle_request_with_body(
        "POST",
        &format!("/sessions/session-1/handoffs/{handoff_id}/claim"),
        temp.path(),
        None,
        Some(
            &json!({
                "expectedGeneration": generation,
                "claimant": "device:phone-1",
                "idempotencyKey": "claim-2",
                "destinationWorkspace": wrong_workspace,
            })
            .to_string(),
        ),
    )?;
    assert_eq!(workspace_conflict.status, 409);
    let body: Value = serde_json::from_str(&workspace_conflict.body)?;
    assert_eq!(body["error"]["code"], "workspace_diverged");
    Ok(())
}

#[test]
fn events_response_has_paginated_envelope_with_next_cursor() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"first"}"#),
    )?;
    handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"second"}"#),
    )?;

    let events = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;

    assert_eq!(events.status, 200);
    let body: serde_json::Value = serde_json::from_str(&events.body)?;
    assert!(body["events"].is_array());
    assert_eq!(body["events"].as_array().unwrap().len(), 2);
    assert!(body["events"][0]["seq"].as_i64().unwrap() > 0);
    assert!(
        body["events"][1]["seq"].as_i64().unwrap() > body["events"][0]["seq"].as_i64().unwrap()
    );
    assert!(body["nextCursor"]["afterSeq"].as_i64().is_some());
    assert_eq!(body["hasMore"], false);
    Ok(())
}

#[test]
fn events_response_trims_a_page_before_the_transport_body_cap() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let data = "x".repeat(crate::daemon::MAX_SOCKET_BODY_BYTES / 2 + 32 * 1024);
    for index in 1..=2 {
        store::insert_event(
            &conn,
            &store::EventRecord {
                seq: 0,
                id: format!("large-event-{index}"),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: json!({ "data": data.clone() }).to_string(),
                created_at: "2026-05-19T00:00:00Z".to_string(),
            },
        )?;
    }
    drop(conn);

    let unbounded = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;
    assert_eq!(unbounded.status, 413);
    let unbounded_body: Value = serde_json::from_str(&unbounded.body)?;
    assert_eq!(unbounded_body["error"]["code"], "event_response_too_large");

    let first = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=2",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(first.status, 200);
    assert!(first.body.len() < crate::daemon::MAX_SOCKET_BODY_BYTES);
    let first: EventsResponse = serde_json::from_str(&first.body)?;
    assert_eq!(first.events.len(), 1);
    assert!(first.has_more);
    let cursor = first.next_cursor.expect("trimmed page cursor").after_seq;

    let second = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&limit=2&afterSeq={cursor}"),
        temp_dir.path(),
        None,
    )?;
    assert_eq!(second.status, 200);
    assert!(second.body.len() < crate::daemon::MAX_SOCKET_BODY_BYTES);
    let second: EventsResponse = serde_json::from_str(&second.body)?;
    assert_eq!(second.events.len(), 1);
    assert!(!second.has_more);
    Ok(())
}

#[test]
fn individually_oversized_event_returns_a_small_explicit_error() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    store::insert_event(
        &conn,
        &store::EventRecord {
            seq: 0,
            id: "oversized-event".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: json!({
                "data": "x".repeat(crate::daemon::MAX_SOCKET_BODY_BYTES)
            })
            .to_string(),
            created_at: "2026-05-19T00:00:00Z".to_string(),
        },
    )?;
    drop(conn);

    let response = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=1",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 413);
    assert!(response.body.len() < crate::daemon::MAX_SOCKET_BODY_BYTES);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "event_response_too_large");
    Ok(())
}

#[test]
fn oversized_corrupt_db_event_is_rejected_before_payload_materialization() -> anyhow::Result<()> {
    assert!(
        rusqlite::version_number() >= 3_043_000,
        "the bundled SQLite must provide metadata-only octet_length()"
    );
    let scratch_root = std::env::current_dir()?.join("target");
    std::fs::create_dir_all(&scratch_root)?;
    let temp_dir = tempfile::Builder::new()
        .prefix("oversized-event-regression-")
        .tempdir_in(scratch_root)?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let path = store_path(temp_dir.path());
    let conn = store::open_initialized_store(&path)?;
    store::insert_event(
        &conn,
        &store::EventRecord {
            seq: 0,
            id: "before".to_owned(),
            session_id: "session-1".to_owned(),
            kind: "output".to_owned(),
            payload_json: r#"{"data":"before"}"#.to_owned(),
            created_at: "2026-05-19T00:00:00Z".to_owned(),
        },
    )?;
    conn.execute(
        "INSERT INTO events(
             id, session_id, kind, payload_json, created_at, redaction_status
         ) VALUES(
             'oversized-corrupt', 'session-1', 'output',
             CAST(zeroblob(?1) AS TEXT), '2026-05-19T00:00:01Z', 'redacted'
         )",
        [i64::try_from(MAX_EVENT_CANDIDATE_BYTES + 1)?],
    )?;
    store::insert_event(
        &conn,
        &store::EventRecord {
            seq: 0,
            id: "after".to_owned(),
            session_id: "session-1".to_owned(),
            kind: "output".to_owned(),
            payload_json: r#"{"data":"after"}"#.to_owned(),
            created_at: "2026-05-19T00:00:02Z".to_owned(),
        },
    )?;
    let before_seq = conn.query_row("SELECT rowid FROM events WHERE id = 'before'", [], |row| {
        row.get::<_, i64>(0)
    })?;
    let oversized_seq = conn.query_row(
        "SELECT rowid FROM events WHERE id = 'oversized-corrupt'",
        [],
        |row| row.get::<_, i64>(0),
    )?;
    let after_seq = conn.query_row("SELECT rowid FROM events WHERE id = 'after'", [], |row| {
        row.get::<_, i64>(0)
    })?;
    drop(conn);

    let conn = store::open_initialized_store(&path)?;
    // Keep SQLite from returning the corrupt payload. Metadata-only length
    // inspection remains legal, while any attempt to materialize it fails
    // with SQLITE_TOOBIG.
    // SAFETY: `conn` owns a live SQLite connection for the duration of the
    // call, and sqlite3_limit does not retain the handle.
    let previous_limit = unsafe {
        rusqlite::ffi::sqlite3_limit(
            conn.handle(),
            rusqlite::ffi::SQLITE_LIMIT_LENGTH,
            1024 * 1024,
        )
    };
    assert!(previous_limit > 1024 * 1024);

    let candidates = store::list_event_candidates(&conn, "session-1", None, 3)?;
    assert_eq!(
        candidates
            .candidates
            .iter()
            .map(|candidate| candidate.seq)
            .collect::<Vec<_>>(),
        [before_seq, oversized_seq, after_seq]
    );
    assert!(
        candidates.candidates[1].allocation_bytes > MAX_EVENT_CANDIDATE_BYTES,
        "the corrupt row must be rejected from byte-length metadata"
    );

    let loaded = std::cell::RefCell::new(Vec::new());
    let (first, first_stats) = bounded_events_response_from_source(
        Some(3),
        None,
        |after, limit| store::list_event_candidates(&conn, "session-1", after, limit),
        |seq| {
            loaded.borrow_mut().push(seq);
            store::get_event_by_seq(&conn, "session-1", seq)
        },
    )?;
    assert_eq!(first.status, 200);
    let first: EventsResponse = serde_json::from_str(&first.body)?;
    assert_eq!(
        first
            .events
            .iter()
            .map(|event| event.id.as_str())
            .collect::<Vec<_>>(),
        ["before"]
    );
    assert_eq!(
        first
            .next_cursor
            .expect("cursor before oversized row")
            .after_seq,
        before_seq
    );
    assert!(first.has_more);
    assert_eq!(first_stats.events_loaded, 1);
    assert_eq!(*loaded.borrow(), [before_seq]);

    let (second, second_stats) = bounded_events_response_from_source(
        Some(3),
        Some(before_seq),
        |after, limit| store::list_event_candidates(&conn, "session-1", after, limit),
        |seq| {
            loaded.borrow_mut().push(seq);
            store::get_event_by_seq(&conn, "session-1", seq)
        },
    )?;
    assert_eq!(second.status, 413);
    let second: Value = serde_json::from_str(&second.body)?;
    assert_eq!(second["error"]["code"], "event_response_too_large");
    assert_eq!(second["error"]["details"]["eventId"], "oversized-corrupt");
    assert_eq!(second["error"]["details"]["seq"], oversized_seq);
    assert_eq!(second_stats.events_loaded, 0);
    assert_eq!(
        *loaded.borrow(),
        [before_seq],
        "listing must not ask SQLite to retrieve the oversized payload"
    );
    assert!(
        store::get_event_by_seq(&conn, "session-1", oversized_seq).is_err(),
        "the low SQLite length limit proves the corrupt payload cannot be materialized"
    );
    Ok(())
}

#[test]
fn events_response_does_not_materialize_a_thousand_large_candidates() -> anyhow::Result<()> {
    use std::cell::Cell;

    const TOTAL_EVENTS: i64 = 1_000;
    const LARGE_EVENT_BYTES: usize = 2_200_000;
    let candidate_queries = Cell::new(0_usize);
    let loaded_events = Cell::new(0_usize);

    let (response, stats) = bounded_events_response_from_source(
        Some(TOTAL_EVENTS as usize),
        None,
        |after_seq, limit| {
            candidate_queries.set(candidate_queries.get() + 1);
            let first = after_seq.unwrap_or(0) + 1;
            let candidates = (first..=TOTAL_EVENTS)
                .take(limit)
                .map(|seq| store::EventCandidate {
                    seq,
                    event_id: Some(format!("large-event-{seq}")),
                    allocation_bytes: LARGE_EVENT_BYTES,
                    encoded_lower_bound_bytes: Some(LARGE_EVENT_BYTES),
                })
                .collect();
            Ok(store::EventCandidatePage { candidates })
        },
        |seq| {
            loaded_events.set(loaded_events.get() + 1);
            let mut payload_json = String::with_capacity(LARGE_EVENT_BYTES);
            payload_json.push_str(r#"{"data":""#);
            payload_json.extend(std::iter::repeat_n(
                'x',
                LARGE_EVENT_BYTES - r#"{"data":""#.len() - 2,
            ));
            payload_json.push_str(r#""}"#);
            Ok(Some(store::EventRecord {
                seq,
                id: format!("large-event-{seq}"),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json,
                created_at: "2026-05-19T00:00:00Z".to_string(),
            }))
        },
    )?;

    assert_eq!(response.status, 200);
    assert!(response.body.len() < coven_client::MAX_RESPONSE_BODY_BYTES);
    let body: EventsResponse = serde_json::from_str(&response.body)?;
    assert_eq!(body.events.len(), 1);
    assert!(body.has_more);
    assert_eq!(body.next_cursor.expect("bounded cursor").after_seq, 1);
    assert_eq!(candidate_queries.get(), 1);
    assert_eq!(stats.candidate_batches, 1);
    assert_eq!(stats.peak_candidate_batch, EVENT_CANDIDATE_BATCH_LIMIT);
    assert_eq!(stats.candidates_examined, 2);
    assert_eq!(stats.events_loaded, 1);
    assert_eq!(loaded_events.get(), 1);
    assert!(
        stats.events_loaded < TOTAL_EVENTS as usize,
        "large candidates must be rejected by metadata before aggregate allocation"
    );
    assert!(stats.peak_loaded_event_bytes <= MAX_EVENT_CANDIDATE_BYTES);
    Ok(())
}

#[test]
fn events_endpoint_supports_after_seq_cursor() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    for data in &["a", "b", "c"] {
        handle_request_with_body(
            "POST",
            "/sessions/session-1/input",
            temp_dir.path(),
            None,
            Some(&format!(r#"{{"data":"{data}"}}"#)),
        )?;
    }

    let all = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;
    let all_body: serde_json::Value = serde_json::from_str(&all.body)?;
    let first_seq = all_body["events"][0]["seq"].as_i64().unwrap();

    let after = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&afterSeq={first_seq}"),
        temp_dir.path(),
        None,
    )?;
    let after_body: serde_json::Value = serde_json::from_str(&after.body)?;
    assert_eq!(after.status, 200);
    assert_eq!(after_body["events"].as_array().unwrap().len(), 2);
    Ok(())
}

#[test]
fn simultaneous_event_polls_see_new_commits_without_sharing_snapshots() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    insert_test_session(root, "poll")?;
    let mut writer = store::open_store(&store_path(root))?;
    let transaction = writer.transaction()?;
    store::insert_json_event(
        &transaction,
        "poll",
        "output",
        &json!({"data": "first"}),
        "2026-05-19T00:00:00Z",
    )?;

    // Start together on each side of a real commit. Join every reader
    // before the next phase so no wall-clock assumption selects the result.
    let poll = |expected: usize| -> anyhow::Result<()> {
        let start = parking_lot::RwLock::new(());
        std::thread::scope(|scope| {
            // Unwinding during spawn also releases the waiting readers.
            let hold = start.write();
            let readers = (0..16)
                .map(|_| {
                    scope.spawn(|| {
                        drop(start.read());
                        list_session_events(root, "poll", "limit=1")
                    })
                })
                .collect::<Vec<_>>();
            drop(hold);
            for reader in readers {
                let response = reader.join().expect("event reader panicked")?;
                assert_eq!(response.status, 200);
                let body: serde_json::Value = serde_json::from_str(&response.body)?;
                let events = body["events"].as_array().unwrap();
                assert_eq!(events.len(), expected);
                for event in events {
                    assert_eq!(event["session_id"], "poll");
                    assert_eq!(event["kind"], "output");
                    assert_eq!(event["payload_json"], json!({"data": "first"}).to_string());
                }
            }
            Ok(())
        })
    };
    poll(0)?;
    transaction.commit()?;
    poll(1)
}

#[test]
fn event_poll_initializes_cold_homes_then_reads_fresh_commits_read_only() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = store_path(home.path());
    let cold = list_session_events(home.path(), "missing", "")?;
    assert_eq!(cold.status, 404);
    let first = store::open_event_page(&path)?;
    assert!(first.is_readonly("main")?);
    assert!(first.execute_batch("CREATE TABLE unexpected(id)").is_err());
    let writer = store::open_store(&path)?;
    writer.execute_batch("CREATE TABLE page_test(id); INSERT INTO page_test VALUES (42)")?;
    let second = store::open_event_page(&path)?;
    assert!(second.is_readonly("main")?);
    assert_eq!(
        second.query_row("SELECT id FROM page_test", [], |row| row.get::<_, i64>(0))?,
        42
    );
    Ok(())
}

#[test]
fn events_endpoint_supports_limit_param() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    for data in &["a", "b", "c", "d"] {
        handle_request_with_body(
            "POST",
            "/sessions/session-1/input",
            temp_dir.path(),
            None,
            Some(&format!(r#"{{"data":"{data}"}}"#)),
        )?;
    }

    let limited = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=2",
        temp_dir.path(),
        None,
    )?;
    let body: serde_json::Value = serde_json::from_str(&limited.body)?;
    assert_eq!(limited.status, 200);
    assert_eq!(body["events"].as_array().unwrap().len(), 2);
    assert_eq!(body["hasMore"], true);
    Ok(())
}

#[test]
fn events_endpoint_without_limit_returns_more_than_the_maximum_page() -> anyhow::Result<()> {
    const TOTAL_EVENTS: usize = 1_005;

    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    insert_numbered_test_events(temp_dir.path(), "session-1", TOTAL_EVENTS)?;

    let response = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    let body: EventsResponse = serde_json::from_str(&response.body)?;
    assert_eq!(body.events.len(), TOTAL_EVENTS);
    assert_eq!(body.events.first().unwrap().id, "event-1");
    assert_eq!(
        body.events.last().unwrap().id,
        format!("event-{TOTAL_EVENTS}")
    );
    assert!(!body.has_more);
    Ok(())
}

#[test]
fn events_endpoint_explicit_maximum_limit_still_paginates() -> anyhow::Result<()> {
    const TOTAL_EVENTS: usize = 1_005;

    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    insert_numbered_test_events(temp_dir.path(), "session-1", TOTAL_EVENTS)?;

    let first = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=1000",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(first.status, 200);
    let first: EventsResponse = serde_json::from_str(&first.body)?;
    assert_eq!(first.events.len(), 1_000);
    assert!(first.has_more);
    let cursor = first.next_cursor.expect("first page cursor").after_seq;

    let second = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&limit=1000&afterSeq={cursor}"),
        temp_dir.path(),
        None,
    )?;
    assert_eq!(second.status, 200);
    let second: EventsResponse = serde_json::from_str(&second.body)?;
    assert_eq!(second.events.len(), TOTAL_EVENTS - 1_000);
    assert!(!second.has_more);
    assert_eq!(second.events.first().unwrap().id, "event-1001");
    assert_eq!(
        second.events.last().unwrap().id,
        format!("event-{TOTAL_EVENTS}")
    );
    Ok(())
}

#[test]
fn events_endpoint_preserves_cursor_order_across_candidate_batches() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    for index in 1..=40 {
        store::insert_event(
            &conn,
            &store::EventRecord {
                seq: 0,
                id: format!("event-{index}"),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: json!({ "data": index }).to_string(),
                created_at: "2026-05-19T00:00:00Z".to_string(),
            },
        )?;
    }
    drop(conn);

    let first = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=30",
        temp_dir.path(),
        None,
    )?;
    let first: EventsResponse = serde_json::from_str(&first.body)?;
    assert_eq!(first.events.len(), 30);
    assert!(first.has_more);
    assert!(first
        .events
        .windows(2)
        .all(|pair| pair[0].seq < pair[1].seq));
    let cursor = first.next_cursor.expect("first page cursor").after_seq;

    let second = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&limit=30&afterSeq={cursor}"),
        temp_dir.path(),
        None,
    )?;
    let second: EventsResponse = serde_json::from_str(&second.body)?;
    assert_eq!(second.events.len(), 10);
    assert!(!second.has_more);
    assert!(second
        .events
        .windows(2)
        .all(|pair| pair[0].seq < pair[1].seq));
    assert!(second
        .events
        .first()
        .is_some_and(|event| event.seq > cursor));

    let ids = first
        .events
        .into_iter()
        .chain(second.events)
        .map(|event| event.id)
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        (1..=40)
            .map(|index| format!("event-{index}"))
            .collect::<Vec<_>>()
    );
    Ok(())
}

#[test]
fn events_endpoint_combines_after_seq_cursor_with_limit() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    for data in &["a", "b", "c"] {
        handle_request_with_body(
            "POST",
            "/sessions/session-1/input",
            temp_dir.path(),
            None,
            Some(&format!(r#"{{"data":"{data}"}}"#)),
        )?;
    }

    let all = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;
    let all_body: serde_json::Value = serde_json::from_str(&all.body)?;
    let first_seq = all_body["events"][0]["seq"].as_i64().unwrap();

    let page = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&afterSeq={first_seq}&limit=1"),
        temp_dir.path(),
        None,
    )?;

    let body: serde_json::Value = serde_json::from_str(&page.body)?;
    assert_eq!(page.status, 200);
    assert_eq!(body["events"].as_array().unwrap().len(), 1);
    assert!(body["events"][0]["seq"].as_i64().unwrap() > first_seq);
    assert_eq!(body["nextCursor"]["afterSeq"], body["events"][0]["seq"]);
    assert_eq!(body["hasMore"], true);
    Ok(())
}

#[test]
fn events_endpoint_supports_after_event_id_cursor() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    for data in &["a", "b", "c"] {
        handle_request_with_body(
            "POST",
            "/sessions/session-1/input",
            temp_dir.path(),
            None,
            Some(&format!(r#"{{"data":"{data}"}}"#)),
        )?;
    }

    let all = handle_request("GET", "/events?sessionId=session-1", temp_dir.path(), None)?;
    let all_body: serde_json::Value = serde_json::from_str(&all.body)?;
    let first_event_id = all_body["events"][0]["id"].as_str().unwrap();
    let second_event_id = all_body["events"][1]["id"].as_str().unwrap();
    let third_event_id = all_body["events"][2]["id"].as_str().unwrap();

    let after = handle_request(
        "GET",
        &format!("/events?sessionId=session-1&afterEventId={first_event_id}"),
        temp_dir.path(),
        None,
    )?;
    let after_body: serde_json::Value = serde_json::from_str(&after.body)?;
    assert_eq!(after.status, 200);
    assert_eq!(after_body["events"].as_array().unwrap().len(), 2);
    assert_eq!(after_body["events"][0]["id"], second_event_id);
    assert_eq!(after_body["events"][1]["id"], third_event_id);
    Ok(())
}

#[test]
fn events_endpoint_clamps_zero_limit_to_one_event() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    for data in &["a", "b"] {
        handle_request_with_body(
            "POST",
            "/sessions/session-1/input",
            temp_dir.path(),
            None,
            Some(&format!(r#"{{"data":"{data}"}}"#)),
        )?;
    }

    let response = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=0",
        temp_dir.path(),
        None,
    )?;

    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(response.status, 200);
    assert_eq!(body["events"].as_array().unwrap().len(), 1);
    assert_eq!(body["hasMore"], true);
    Ok(())
}

#[test]
fn events_endpoint_returns_structured_error_for_missing_session_id() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/events", temp_dir.path(), None)?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    Ok(())
}

#[test]
fn events_endpoint_returns_structured_error_for_non_integer_limit() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request(
        "GET",
        "/events?sessionId=session-1&limit=foo",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    assert!(response.body.contains(r#""limit":"foo""#));
    Ok(())
}

#[test]
fn events_endpoint_returns_structured_error_for_non_integer_after_seq() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request(
        "GET",
        "/events?sessionId=session-1&afterSeq=foo",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    assert!(response.body.contains(r#""afterSeq":"foo""#));
    Ok(())
}

#[test]
fn events_endpoint_validates_limit_before_session_lookup() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request(
        "GET",
        "/events?sessionId=ghost&limit=foo",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    assert!(response.body.contains(r#""limit":"foo""#));
    Ok(())
}

#[test]
fn events_endpoint_validates_after_seq_before_session_lookup() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request(
        "GET",
        "/events?sessionId=ghost&afterSeq=foo",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    assert!(response.body.contains(r#""afterSeq":"foo""#));
    Ok(())
}

#[test]
fn events_endpoint_returns_structured_error_for_unknown_session() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/events?sessionId=ghost", temp_dir.path(), None)?;

    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"session_not_found""#));
    Ok(())
}

#[test]
fn get_session_log_returns_log_lines_from_events() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let conn = store::open_store(&store_path(home))?;
    let session = store::SessionRecord {
        id: "sess-log".into(),
        project_root: "/tmp/proj".into(),
        harness: "claude".into(),
        title: "demo".into(),
        status: "running".into(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&conn, &session)?;
    insert_event(&conn, home, "sess-log", "input", json!({"text": "hello"}))?;
    insert_event(&conn, home, "sess-log", "output", json!({"text": "world"}))?;
    insert_event(&conn, home, "sess-log", "error", json!({"message": "boom"}))?;
    drop(conn);

    let response = handle_request("GET", "/api/v1/sessions/sess-log/log", home, None)?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    let lines = body.as_array().expect("array body");
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["level"], "info");
    assert!(lines[0]["message"].as_str().unwrap().contains("hello"));
    assert_eq!(lines[2]["level"], "error");
    assert!(lines[2]["message"].as_str().unwrap().contains("boom"));
    Ok(())
}

#[test]
fn logs_and_events_return_redacted_payloads_by_default() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let conn = store::open_store(&store_path(home))?;
    let session = store::SessionRecord {
        id: "sess-secret".into(),
        project_root: "/tmp/proj".into(),
        harness: "codex".into(),
        title: "demo".into(),
        status: "running".into(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&conn, &session)?;
    let fake = fake_openai_key();
    insert_event(
        &conn,
        home,
        "sess-secret",
        "input",
        json!({"data": format!("Authorization: Bearer {fake}")}),
    )?;
    drop(conn);

    let log = handle_request("GET", "/api/v1/sessions/sess-secret/log", home, None)?;
    let events = handle_request("GET", "/api/v1/events?sessionId=sess-secret", home, None)?;
    let alias = handle_request("GET", "/api/v1/sessions/sess-secret/events", home, None)?;

    for response in [log, events, alias] {
        assert_eq!(response.status, 200);
        assert!(!response.body.contains(&fake));
        assert!(response.body.contains("[REDACTED]"));
    }
    Ok(())
}

#[test]
fn raw_artifact_endpoint_is_disabled_by_default() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let conn = store::open_store(&store_path(home))?;
    let session = store::SessionRecord {
        id: "sess-secret".into(),
        project_root: "/tmp/proj".into(),
        harness: "codex".into(),
        title: "demo".into(),
        status: "running".into(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&conn, &session)?;
    drop(conn);

    let response = handle_request(
        "GET",
        "/api/v1/sessions/sess-secret/artifacts/event-1?raw=1",
        home,
        None,
    )?;

    assert_eq!(response.status, 403);
    assert!(response.body.contains(r#""code":"raw_artifacts_disabled""#));
    assert!(!response.body.contains("payload"));
    Ok(())
}

#[test]
fn raw_artifact_endpoint_returns_404_for_expired_artifact() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(home.join("privacy.toml"), "persist_raw_artifacts = true\n")?;
    let conn = store::open_store(&store_path(home))?;
    let session = store::SessionRecord {
        id: "sess-secret".into(),
        project_root: "/tmp/proj".into(),
        harness: "codex".into(),
        title: "demo".into(),
        status: "running".into(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&conn, &session)?;
    insert_event(
        &conn,
        home,
        "sess-secret",
        "input",
        json!({"data": "secret"}),
    )?;
    let event_id = store::list_events(&conn, "sess-secret")?
        .pop()
        .expect("event")
        .id;
    store::insert_sensitive_artifact(
        &conn,
        &store::SensitiveArtifactRecord {
            id: "artifact-1".into(),
            session_id: "sess-secret".into(),
            event_id,
            kind: "input".into(),
            nonce: vec![0; 24],
            ciphertext: vec![1, 2, 3],
            created_at: "2026-01-01T00:00:00Z".into(),
            expires_at: "2026-01-02T00:00:00Z".into(),
        },
    )?;
    drop(conn);

    let response = handle_request(
        "GET",
        "/api/v1/sessions/sess-secret/artifacts/artifact-1?raw=1",
        home,
        None,
    )?;

    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"artifact_expired""#));
    assert!(!response.body.contains("payload"));
    Ok(())
}

#[test]
fn get_session_log_returns_404_for_unknown_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let response = handle_request("GET", "/api/v1/sessions/missing/log", temp.path(), None)?;
    assert_eq!(response.status, 404);
    assert!(
        response.body.contains(r#""sessionId":"missing""#),
        "expected sessionId 'missing' (not 'missing/log'); got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn post_cast_records_event_and_returns_result() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({
        "code": "/status",
        "target": null,
    });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/cast",
        temp.path(),
        None,
        Some(&body.to_string()),
    )?;
    assert_eq!(response.status, 202);
    let result: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(result["accepted"], true);
    assert!(result["cast_id"]
        .as_str()
        .expect("cast_id")
        .starts_with("cast-"));
    assert_eq!(result["echo"], "/status");
    Ok(())
}

#[test]
fn post_cast_with_target_logs_event_to_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();

    let conn = store::open_store(&store_path(home))?;
    let session = store::SessionRecord {
        id: "sess-target".into(),
        project_root: "/tmp/proj".into(),
        harness: "claude".into(),
        title: "demo".into(),
        status: "running".into(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session(&conn, &session)?;
    drop(conn);

    let body = json!({ "code": "/handoff", "target": "sess-target" });
    let response =
        handle_request_with_body("POST", "/api/v1/cast", home, None, Some(&body.to_string()))?;
    assert_eq!(response.status, 202);
    let result: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(result["accepted"], true);
    assert_eq!(result["echo"], "/handoff → sess-target");

    // Verify the cast landed as an event on the target session, not __cockpit__.
    let log_response = handle_request("GET", "/api/v1/sessions/sess-target/log", home, None)?;
    assert_eq!(log_response.status, 200);
    let lines: serde_json::Value = serde_json::from_str(&log_response.body)?;
    let arr = lines.as_array().expect("array body");
    assert_eq!(arr.len(), 1);
    assert!(
        arr[0]["message"].as_str().unwrap().contains("/handoff"),
        "expected log message to contain code; got: {}",
        arr[0]["message"]
    );
    Ok(())
}

#[test]
fn familiar_audit_event_filter_accepts_every_ledger_event_type() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    for event in [
        "proposal_submitted",
        "proposal_window_opened",
        "proposal_approved",
        "proposal_rejected",
        "proposal_vetoed",
        "ward_updated",
        "memory_entry_admitted",
        "principal_authorized_write",
        "validation_verdict",
        "compaction_ledger",
        "apply_audit",
    ] {
        let path = format!("/api/v1/familiars/sage/audit?event={event}");
        let response = handle_request("GET", &path, home, None)?;
        assert_eq!(response.status, 200, "event {event} got {}", response.body);
    }
    Ok(())
}
