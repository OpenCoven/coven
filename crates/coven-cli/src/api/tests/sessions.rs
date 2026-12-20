use super::*;

#[test]
fn agy_chat_policy_is_exact_and_stream_only() {
    use crate::harness::{HarnessLaunchMode as Mode, LaunchPolicy, Permission};
    let mut edit = json!({"launchPolicy":{"approval":"one-turn","sandbox":"accept-edits"}});
    assert_eq!(
        launch_policy_from_payload(&edit, "agy", Mode::Stream).unwrap(),
        Some(LaunchPolicy::AntigravityEditTurn)
    );
    assert!(launch_policy_from_payload(&edit, "agy", Mode::NonInteractive).is_err());
    edit["launchPolicy"]["addDirs"] = json!([]);
    assert!(launch_policy_from_payload(&edit, "agy", Mode::Stream).is_err());
    let request = json!({"launchPolicy":{"approval":"never","sandbox":"read-only"}});
    assert_eq!(
        launch_policy_from_payload(&request, "agy", Mode::Stream).unwrap(),
        Some(LaunchPolicy::EnforcedPermission(Permission::ReadOnly))
    );
    for (agent, mode) in [
        ("agy", Mode::NonInteractive),
        ("agy", Mode::Interactive),
        ("codex", Mode::Stream),
        ("claude", Mode::Stream),
    ] {
        assert!(launch_policy_from_payload(&request, agent, mode).is_err());
    }
    for (field, value) in [
        ("approval", json!("auto")),
        ("sandbox", json!("workspace-write")),
        ("addDirs", json!(["/outside"])),
    ] {
        let mut invalid = request.clone();
        invalid["launchPolicy"][field] = value;
        assert!(launch_policy_from_payload(&invalid, "agy", Mode::Stream).is_err());
    }
}

#[test]
fn chat_stream_text_requires_an_explicit_claude_stream() {
    let project = tempfile::tempdir().unwrap();
    let mut body = json!({"projectRoot":project.path(),"harness":"claude","prompt":"hello","launchMode":"stream"});
    assert!(!session_launch_from_payload(&body).unwrap().stream_text);
    body["streamText"] = json!(true);
    assert!(session_launch_from_payload(&body).unwrap().stream_text);
    body["launchMode"] = json!("nonInteractive");
    assert!(session_launch_from_payload(&body).is_err());
    body["launchMode"] = json!("stream");
    body["harness"] = json!("codex");
    assert!(session_launch_from_payload(&body).is_err());
    body["harness"] = json!("claude");
    body["streamText"] = json!("yes");
    assert!(session_launch_from_payload(&body).is_err());
}

#[test]
fn default_authorized_launch_refuses_before_launch_or_ownership() {
    struct CountingRuntime {
        launches: std::sync::atomic::AtomicUsize,
    }

    impl SessionRuntime for CountingRuntime {
        fn launch_session(&self, _launch: &SessionLaunch) -> Result<()> {
            self.launches
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }

        fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    let extension: crate::automations::contract::authority::AutomationAuthorityExtension =
        serde_json::from_value(
            crate::automations::contract::authority::test_support::authority_extensions_value()
                [crate::automations::contract::authority::AUTHORITY_EXTENSION_KEY]
                .clone(),
        )
        .unwrap();
    let authority =
        crate::automations::authority_projection::AutomationAuthorityConsumerProjection::from_validated(
            &extension,
        );
    let launch = SessionLaunch {
        stream_text: false,
        id: "session-authority-refusal".to_string(),
        project_root: "/work/project".to_string(),
        cwd: "/work/project".to_string(),
        harness: "coven-code".to_string(),
        model: None,
        launch_mode: HarnessLaunchMode::NonInteractive,
        launch_policy: None,
        prompt: "Do the thing.".to_string(),
        title: "authority refusal".to_string(),
        conversation: None,
        conversation_id: None,
        familiar_id: Some("charm".to_string()),
        caller_familiar_id: None,
    };
    let runtime = CountingRuntime {
        launches: std::sync::atomic::AtomicUsize::new(0),
    };
    let ownership_callbacks = std::sync::atomic::AtomicUsize::new(0);
    let mut ownership_established = || {
        ownership_callbacks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    };

    let error = runtime
        .launch_authorized_contained_adopted_session(
            &launch,
            Some(&authority),
            None,
            &mut ownership_established,
        )
        .expect_err("the default runtime must reject authority projections");

    assert_eq!(
        error.to_string(),
        "runtime does not accept automation authority projections; no process started"
    );
    assert_eq!(
        runtime.launches.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert_eq!(
        ownership_callbacks.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[test]
fn session_action_routes_preserve_the_raw_v1_remainder() {
    assert_eq!(
        session_action_id("/sessions/engine/42/input", "/input"),
        "engine/42"
    );
    assert_eq!(
        session_action_id("/sessions/engine%2F42/kill", "/kill"),
        "engine%2F42"
    );
}

#[test]
fn nested_session_routes_preserve_raw_v1_components() {
    let (session_id, handoff_id) =
        handoff_route_parts("/sessions/engine/42/handoffs/handoff%2Fid/claim", "/claim")
            .expect("structurally valid handoff route");
    assert_eq!(session_id, "engine/42");
    assert_eq!(handoff_id, "handoff%2Fid");
}

/// An opaque id that itself begins with `/sessions/` (e.g. because a
/// caller doubled the collection prefix) must survive as one structural
/// removal, not collapse through repeated matches of the same prefix.
/// `trim_start_matches` strips *every* leading occurrence of the pattern,
/// so `"/sessions//sessions/victim/input"` would previously resolve to
/// the unrelated id `"victim"` instead of the literal `"/sessions/victim"`.
#[test]
fn session_action_routes_do_not_collapse_a_repeated_sessions_prefix() {
    assert_eq!(
        session_action_id("/sessions//sessions/victim/input", "/input"),
        "/sessions/victim"
    );
    assert_eq!(
        session_action_id("/sessions//sessions/victim/kill", "/kill"),
        "/sessions/victim"
    );
    assert_eq!(
        session_action_id("/sessions//sessions/victim/complete", "/complete"),
        "/sessions/victim"
    );
    assert_eq!(
        session_action_id("/sessions//sessions/victim/events", "/events"),
        "/sessions/victim"
    );
    assert_eq!(
        session_action_id("/sessions//sessions/victim/handoffs", "/handoffs"),
        "/sessions/victim"
    );
}

#[test]
fn nested_session_routes_do_not_collapse_a_repeated_sessions_prefix() {
    let (session_id, handoff_id) = handoff_route_parts(
        "/sessions//sessions/victim/handoffs/handoff-id/claim",
        "/claim",
    )
    .expect("structurally valid handoff route");
    assert_eq!(session_id, "/sessions/victim");
    assert_eq!(handoff_id, "handoff-id");
}

#[test]
fn sessions_endpoint_keeps_legacy_array_and_supports_cursor_pages() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let conn = store::open_store(&store_path(home))?;
    for (id, created_at) in [
        ("oldest", "2026-07-29T00:00:00Z"),
        ("middle", "2026-07-29T01:00:00Z"),
        ("newest", "2026-07-29T02:00:00Z"),
    ] {
        store::insert_session(
            &conn,
            &store::SessionRecord {
                id: id.to_string(),
                project_root: "/repo".to_string(),
                harness: "codex".to_string(),
                title: id.to_string(),
                status: "completed".to_string(),
                exit_code: Some(0),
                archived_at: None,
                created_at: created_at.to_string(),
                updated_at: created_at.to_string(),
                conversation_id: None,
                familiar_id: None,
                execution_binding: None,
                labels: Vec::new(),
                visibility: "private".to_string(),
                external: false,
                transcript_path: None,
            },
        )?;
    }
    drop(conn);

    let legacy = handle_request("GET", "/api/v1/sessions", home, None)?;
    let legacy: Vec<store::SessionRecord> = serde_json::from_str(&legacy.body)?;
    assert_eq!(legacy.len(), 3);

    let first = handle_request("GET", "/api/v1/sessions?limit=2", home, None)?;
    let first: SessionPageResponse = serde_json::from_str(&first.body)?;
    assert_eq!(
        first
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["newest", "middle"]
    );
    let cursor = first.next_cursor.expect("first page must continue");
    let second = handle_request(
        "GET",
        &format!("/api/v1/sessions?limit=2&cursor={cursor}"),
        home,
        None,
    )?;
    let second: SessionPageResponse = serde_json::from_str(&second.body)?;
    assert_eq!(
        second
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["oldest"]
    );
    assert!(second.next_cursor.is_none());

    for path in [
        "/api/v1/sessions?limit=0",
        "/api/v1/sessions?limit=1001",
        "/api/v1/sessions?includeArchived=yes",
        "/api/v1/sessions?cursor=not-a-valid-cursor",
    ] {
        let response = handle_request("GET", path, home, None)?;
        assert_eq!(response.status, 400, "path {path}");
        let body: serde_json::Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "invalid_request");
    }

    let conn = store::open_store(&store_path(home))?;
    store::archive_session(&conn, "oldest", "2026-07-29T03:00:00Z")?;
    let included = handle_request(
        "GET",
        "/api/v1/sessions?limit=10&includeArchived=true",
        home,
        None,
    )?;
    assert_eq!(included.status, 200);
    let included: SessionPageResponse = serde_json::from_str(&included.body)?;
    assert_eq!(included.sessions.len(), 3);
    assert_eq!(included.sessions[2].id, "oldest");
    assert!(included.sessions[2].archived_at.is_some());
    Ok(())
}

#[test]
fn travel_profile_generation_returns_compressed_read_only_profile_metadata() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(
            r#"{
                "familiarId":"sage",
                "workspaceId":"workspace-1",
                "expiresInSeconds":604800,
                "staleAfterSeconds":172800,
                "includeContext":["memory","workspace","policy"]
            }"#,
        ),
    )?;

    assert_eq!(response.status, 201);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["version"], "0.1");
    assert!(body["profileId"].as_str().unwrap().starts_with("travel_"));
    assert_eq!(body["scope"]["familiarId"], "sage");
    assert_eq!(body["scope"]["workspaceId"], "workspace-1");
    assert_eq!(body["permissions"]["mode"], "travel-read-only");
    assert_eq!(body["permissions"]["allowMemoryOverwrite"], false);
    assert_eq!(body["permissions"]["allowHeavyweightLocalWork"], false);
    assert_eq!(body["encoding"], "gzip+base64");
    assert!(body["profileBlob"].as_str().unwrap().len() > 16);
    assert!(body["contentHash"].as_str().unwrap().starts_with("sha256:"));
    assert!(body["generatedAt"].as_str().unwrap().contains('T'));
    assert!(body["sourceHub"]["hubId"]
        .as_str()
        .unwrap()
        .starts_with("hub_"));
    assert!(body["expiresAt"].as_str().unwrap() > body["generatedAt"].as_str().unwrap());
    assert!(body["staleAfter"].as_str().unwrap() > body["generatedAt"].as_str().unwrap());
    Ok(())
}

#[test]
fn travel_profile_generation_reuses_stable_source_hub_identity() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let first = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;
    let second = handle_request_with_body(
        "POST",
        "/api/v1/travel/profiles",
        temp_dir.path(),
        None,
        Some(r#"{"familiarId":"sage","workspaceId":"workspace-1"}"#),
    )?;

    let first: serde_json::Value = serde_json::from_str(&first.body)?;
    let second: serde_json::Value = serde_json::from_str(&second.body)?;
    assert_eq!(first["sourceHub"]["hubId"], second["sourceHub"]["hubId"]);
    assert_ne!(first["profileId"], second["profileId"]);
    Ok(())
}

#[test]
fn travel_delta_upload_rejects_expired_profiles() -> anyhow::Result<()> {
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
        "UPDATE travel_profiles SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
        [profile_id],
    )?;
    drop(conn);

    let response = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas",
        temp_dir.path(),
        None,
        Some(
            &serde_json::json!({
                "profileId": profile_id,
                "sourceHubId": profile["sourceHub"]["hubId"],
                "clientId": "laptop-1",
                "events": [{"id":"event-1","kind":"assistant","text":"offline result"}]
            })
            .to_string(),
        ),
    )?;

    assert_eq!(response.status, 409);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "travel_profile_expired");
    Ok(())
}

#[test]
fn travel_state_refuses_local_execution_for_expired_profile() -> anyhow::Result<()> {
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
        "UPDATE travel_profiles SET expires_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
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
    assert_eq!(body["profileFreshness"], "expired");
    assert_eq!(body["travelExecutionAllowed"], false);
    Ok(())
}

#[test]
fn scheduler_decision_rejects_laptop_local_work_when_travel_battery_is_low() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let request = serde_json::json!({
        "jobId": "job-local-notes",
        "requiredCapabilities": ["shell"],
        "taskWeight": "lightweight",
        "travelState": "travel_local",
        "nodes": [
            {
                "nodeId": "laptop-travel",
                "role": "laptop_local",
                "available": true,
                "capabilities": ["shell"],
                "queuePressure": 0,
                "batteryPercent": 9,
                "powerSource": "battery"
            }
        ]
    });

    let response = handle_request_with_body(
        "POST",
        "/api/v1/scheduler/decisions",
        temp_dir.path(),
        None,
        Some(&request.to_string()),
    )?;

    assert_eq!(response.status, 409);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "no_scheduler_target");
    assert_eq!(body["error"]["details"]["travelState"], "travel_local");
    assert_eq!(body["error"]["details"]["batteryAware"], true);
    Ok(())
}

#[test]
fn control_action_reports_launch_as_running_until_completion_evidence() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let create_body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:running-daily-notes:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "daily-notes",
            "name": "Daily notes",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "cwd": "/work/project",
            "familiarId": "charm",
            "prompt": "Write the daily reflection."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&create_body),
    )?;
    assert_eq!(response.status, 200);

    let run_body = json!({
        "action": "coven.automations.run",
        "id": "daily-notes"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&run_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(
        response.body.contains(r#""status":"running""#),
        "{}",
        response.body
    );
    assert!(
        response.body.contains(r#""sessionId":"session-"#),
        "{}",
        response.body
    );

    let runs_body = json!({
        "action": "coven.automations.runs",
        "id": "daily-notes"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&runs_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""runs":[{""#), "{}", response.body);
    assert!(
        response.body.contains(r#""status":"running""#),
        "{}",
        response.body
    );
    Ok(())
}

#[test]
fn routes_sessions_list_and_detail_requests_to_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    let session = crate::store::SessionRecord {
        id: "session-1".to_string(),
        project_root: "/repo".to_string(),
        harness: "codex".to_string(),
        title: "hello from coven".to_string(),
        status: "created".to_string(),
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

    let list = handle_request("GET", "/sessions", temp_dir.path(), None)?;
    let detail = handle_request("GET", "/sessions/session-1", temp_dir.path(), None)?;

    assert_eq!(list.status, 200);
    assert!(list.body.contains(r#""id":"session-1""#));
    assert_eq!(detail.status, 200);
    assert!(detail.body.contains(r#""title":"hello from coven""#));
    Ok(())
}

#[test]
fn returns_not_found_for_unknown_session() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/sessions/missing", temp_dir.path(), None)?;

    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"session_not_found""#));
    Ok(())
}

#[test]
fn session_policy_guard_preserves_other_legacy_parsing() -> anyhow::Result<()> {
    for authority in [RequestAuthority::OwnerLocalIpc, RequestAuthority::Tcp] {
        let temp = tempfile::tempdir()?;
        let runtime = RecordingRuntime::default();
        let root = serde_json::to_string(temp.path())?;
        let body = format!(
            r#"{{"projectRoot":{root},"harness":"codex","prompt":"first","prompt":"last","unknown":{{"sessionPolicy":null}}}}"#
        );
        let response = handle_request_with_runtime_and_authority(
            "POST",
            "/api/v1/sessions",
            temp.path(),
            None,
            Some(&body),
            &runtime,
            authority,
        )?;
        assert_eq!(response.status, 201, "{}", response.body);
        let launches = runtime.launches.borrow();
        assert_eq!(launches.len(), 1);
        assert_eq!(launches[0].prompt, "last");
        assert_eq!(launches[0].launch_mode, HarnessLaunchMode::Interactive);
        assert!(launches[0].launch_policy.is_none());
    }
    Ok(())
}

#[test]
fn chat_context_admission_is_not_silently_dropped_at_launch() -> anyhow::Result<()> {
    for intent in [Value::Null, json!({}), json!({"profile": "unknown"})] {
        let temp = tempfile::tempdir()?;
        let project_root = temp.path().join("repo");
        std::fs::create_dir(&project_root)?;
        let runtime = RecordingRuntime::default();
        let body = json!({
            "projectRoot": project_root,
            "harness": "codex",
            "prompt": "hello",
            "contextAdmission": intent
        });
        let response = handle_request_with_runtime(
            "POST",
            "/sessions",
            temp.path(),
            None,
            Some(&body.to_string()),
            &runtime,
        )?;
        assert_eq!(response.status, 400, "{}", response.body);
        assert!(response.body.contains("chat_context_invalid"));
        assert!(runtime.launches.borrow().is_empty());
        assert!(!store_path(temp.path()).exists());
    }
    Ok(())
}

#[test]
fn chat_context_admission_is_not_silently_dropped_at_input() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    insert_test_session(temp.path(), "session-1")?;
    let runtime = RecordingRuntime::default();
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp.path(),
        None,
        Some(r#"{"data":"hello","contextAdmission":null}"#),
        &runtime,
    )?;
    assert_eq!(response.status, 400, "{}", response.body);
    assert!(response.body.contains("chat_context_invalid"));
    assert!(runtime.inputs.borrow().is_empty());
    let events = handle_request("GET", "/events?sessionId=session-1", temp.path(), None)?;
    assert!(!events.body.contains(r#""kind":"input""#));
    Ok(())
}

#[test]
fn chat_context_admission_unverified_profiles_never_reach_runtime_or_store() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();
    for route in ["/sessions", "/api/v1/sessions"] {
        for (harness, mode, retention, revision) in [
            ("codex", "continuity", "retained", "revision:current"),
            ("claude", "fresh", "retained", "revision:current"),
            ("copilot", "fresh", "temporary", "revision:current"),
            ("codex", "continuity", "retained", "revision:stale"),
            ("codex", "continuity", "retained", "revision:revoked"),
        ] {
            let mut intent =
                crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
            intent["manifest"]["harness"] = json!(harness);
            intent["manifest"]["adapterProfile"] = json!(format!("{harness}:not-qualified"));
            intent["manifest"]["mode"] = json!(mode);
            intent["manifest"]["retention"] = json!(retention);
            intent["manifest"]["identity"]["identityRevisionId"] = json!(revision);
            intent["manifestDigest"] = json!(crate::automations::contract::sha256_digest(
                &intent["manifest"]
            )?);
            let body = json!({
                "projectRoot": temp.path(), "harness": harness, "familiarId": "fixture",
                "prompt": "hello", "contextAdmission": intent
            })
            .to_string();
            for _ in 0..2 {
                let response = handle_request_with_runtime(
                    "POST",
                    route,
                    temp.path(),
                    None,
                    Some(&body),
                    &runtime,
                )?;
                assert_eq!(response.status, 503, "{}", response.body);
                assert!(response.body.contains("chat_context_admission_unavailable"));
                assert!(response.body.contains(r#""receiptIssued":false"#));
                assert!(!response.body.contains(revision));
            }
        }
    }
    assert!(runtime.launches.borrow().is_empty());
    assert!(!store_path(temp.path()).exists());
    Ok(())
}

#[test]
fn chat_context_admission_transport_and_alternate_routes_fail_closed() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();
    let intent = crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
    let body = json!({
        "projectRoot": temp.path(), "harness": "codex", "familiarId": "fixture",
        "prompt": "hello", "contextAdmission": intent
    })
    .to_string();
    let response = handle_request_with_runtime_and_authority(
        "POST",
        "/sessions",
        temp.path(),
        None,
        Some(&body),
        &runtime,
        RequestAuthority::Tcp,
    )?;
    assert_eq!(response.status, 403);
    assert!(response.body.contains("chat_context_forbidden"));
    for route in [
        "/adopted-sessions",
        "/sessions/external",
        "/sessions/s/adopted-input",
        "/sessions/s/kill",
        "/sessions/s/handoffs",
        "/sessions/s/complete",
        "/main-session/turn",
        "/main-session/reset",
        "/main-session/rollover",
    ] {
        let response =
            handle_request_with_runtime("POST", route, temp.path(), None, Some(&body), &runtime)?;
        assert_eq!(response.status, 400, "{route}: {}", response.body);
        assert!(response.body.contains("chat_context_wrong_route"));
    }
    for field in ["executionBinding", "requestAdoption"] {
        let mut mixed: Value = serde_json::from_str(&body)?;
        mixed[field] = Value::Null;
        let response = handle_request_with_runtime(
            "POST",
            "/sessions",
            temp.path(),
            None,
            Some(&mixed.to_string()),
            &runtime,
        )?;
        assert!(response.body.contains("chat_context_wrong_route"));
    }
    assert!(runtime.launches.borrow().is_empty());
    assert!(runtime.inputs.borrow().is_empty());
    assert!(!store_path(temp.path()).exists());
    Ok(())
}

#[test]
fn chat_context_admission_cannot_be_dropped_by_other_mutations() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();
    let intent = crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
    let body = json!({
        "projectRoot": temp.path(), "harness": "codex", "familiarId": "fixture",
        "prompt": "hello", "contextAdmission": intent
    })
    .to_string();
    for (method, route) in [
        ("POST", "/api/v1/cast"),
        ("POST", "/api/v1/actions"),
        ("POST", "/api/v1/afs/sessions"),
        ("POST", "/api/v1/hub/jobs"),
        ("PUT", "/api/v1/familiars/fixture/icon"),
        ("PATCH", "/api/v1/sessions/session-1"),
        ("DELETE", "/api/v1/afs/sessions/session-1"),
    ] {
        let response =
            handle_request_with_runtime(method, route, temp.path(), None, Some(&body), &runtime)?;
        assert_eq!(response.status, 400, "{method} {route}: {}", response.body);
        assert!(
            response.body.contains("chat_context_wrong_route"),
            "{method} {route}: {}",
            response.body
        );
        assert!(!store_path(temp.path()).exists());
    }
    assert!(runtime.launches.borrow().is_empty());
    assert!(runtime.inputs.borrow().is_empty());
    Ok(())
}

#[test]
fn chat_context_admission_fresh_input_cannot_reuse_a_session() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();
    let mut intent = crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
    intent["manifest"]["mode"] = json!("fresh");
    intent["manifestDigest"] = json!(crate::automations::contract::sha256_digest(
        &intent["manifest"]
    )?);
    intent["expectedReceipt"] = json!({
        "receiptId": "receipt:unverified",
        "sessionId": "session-1",
        "manifestDigest": intent["manifestDigest"],
        "bindingDigest": intent["manifest"]["identity"]["bindingDigest"]
    });
    let body = json!({"data": "hello", "contextAdmission": intent}).to_string();
    let response = handle_request_with_runtime(
        "POST",
        "/api/v1/sessions/session-1/input",
        temp.path(),
        None,
        Some(&body),
        &runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert!(response.body.contains("manifest.mode"));
    assert!(runtime.inputs.borrow().is_empty());
    assert!(!store_path(temp.path()).exists());
    Ok(())
}

#[test]
fn chat_context_admission_duplicate_keys_cannot_hide_an_intent() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();
    let intent = crate::chat_context_admission::test_intent(temp.path(), "hello", Value::Null);
    let body = json!({
        "projectRoot": temp.path(), "harness": "codex", "familiarId": "fixture",
        "prompt": "hello", "contextAdmission": intent
    })
    .to_string();
    for altered in [
        body.replacen(
            "\"contextAdmission\":",
            "\"contextAdmission\":null,\"contextAdmission\":",
            1,
        ),
        body.replacen(
            "\"contextAdmission\":",
            "\"prompt\":\"hidden\",\"contextAdmission\":",
            1,
        ),
        body.replacen(
            "\"contextAdmission\":",
            "\"\\u0063ontextAdmission\":null,\"contextAdmission\":",
            1,
        ),
    ] {
        let response = handle_request_with_runtime(
            "POST",
            "/sessions",
            temp.path(),
            None,
            Some(&altered),
            &runtime,
        )?;
        assert_eq!(response.status, 400, "{}", response.body);
        assert!(response.body.contains("chat_context_invalid"));
    }
    assert!(runtime.launches.borrow().is_empty());
    assert!(!store_path(temp.path()).exists());
    Ok(())
}

#[test]
fn launch_request_invokes_runtime_and_persists_running_session() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    let cwd = project_root.join("app");
    std::fs::create_dir_all(&cwd)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "cwd": cwd,
        "harness": "codex",
        "model": "openai/gpt-5.6-sol",
        "prompt": "hello coven",
        "title": "Demo"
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
    let list = handle_request("GET", "/sessions", temp_dir.path(), None)?;

    assert_eq!(response.status, 201);
    assert!(response.body.contains(r#""status":"running""#));
    assert_eq!(runtime.launches.borrow().len(), 1);
    assert_eq!(runtime.launches.borrow()[0].harness, "codex");
    assert_eq!(
        runtime.launches.borrow()[0].model.as_deref(),
        Some("openai/gpt-5.6-sol")
    );
    assert_eq!(
        runtime.launches.borrow()[0].launch_mode,
        HarnessLaunchMode::Interactive
    );
    assert_eq!(runtime.launches.borrow()[0].prompt, "hello coven");
    assert_eq!(
        runtime.launches.borrow()[0].project_root,
        project::canonical_project_root(&project_root)?.to_string_lossy()
    );
    assert_eq!(
        runtime.launches.borrow()[0].cwd,
        project::resolve_inside_root(&project::canonical_project_root(&project_root)?, Some(&cwd))?
            .to_string_lossy()
    );
    assert!(list.body.contains(r#""title":"Demo""#));
    Ok(())
}

#[test]
fn launch_request_returns_structured_maintenance_lock_without_creating_session(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&project_root)
        .status()?;
    assert!(init.success());
    let gate = crate::maintenance_gate::MaintenanceGate::discover(&project_root)?;
    let owner = gate.acquire_owner("cave-delete", None)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven"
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

    assert_eq!(response.status, 423);
    assert!(response.body.contains(r#""code":"maintenance_locked""#));
    assert!(response.body.contains("cave-delete"));
    assert!(runtime.launches.borrow().is_empty());
    // Regression (#728 Task 3): an unbound launch must consult the
    // maintenance gate before ever opening (and thereby initializing) the
    // writable store, so a rejected admission leaves no store file behind.
    assert!(
        !store_path(temp_dir.path()).exists(),
        "a maintenance-rejected unbound launch must not initialize the store"
    );
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert!(store::list_sessions(&conn)?.is_empty());
    owner.release()?;
    Ok(())
}

#[test]
fn launch_request_accepts_non_interactive_mode_for_plain_chat() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "hello coven"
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

    assert_eq!(response.status, 201);
    assert_eq!(
        runtime.launches.borrow()[0].launch_mode,
        HarnessLaunchMode::NonInteractive
    );
    assert!(runtime.launches.borrow()[0].model.is_none());
    assert!(runtime.launches.borrow()[0].launch_policy.is_none());
    Ok(())
}

#[test]
fn claude_write_scope_is_separate_owner_local_authority() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("repo");
    std::fs::create_dir(&project)?;
    let scope = json!({"version":2,"primaryRoot":project,"writableRoots":[project],
        "readOnlyRoots":[],"protectedRoots":[]});
    let valid = json!({"projectRoot":project,"harness":"claude","launchMode":"stream",
        "prompt":"write a synthetic artifact","writeScope":scope});
    for (authority, expected) in [
        (RequestAuthority::OwnerLocalIpc, 201),
        (RequestAuthority::Tcp, 403),
    ] {
        let runtime = RecordingRuntime::default();
        let response = handle_request_with_runtime_and_authority(
            "POST",
            "/sessions",
            temp.path(),
            None,
            Some(&valid.to_string()),
            &runtime,
            authority,
        )?;
        assert_eq!(response.status, expected, "{}", response.body);
        if expected == 201 {
            assert!(matches!(
                runtime.launches.borrow()[0].launch_policy,
                Some(LaunchPolicy::ClaudeScopedWrite(_))
            ));
        } else {
            assert!(runtime.launches.borrow().is_empty());
        }
    }
    for (key, value) in [
        ("harness", json!("codex")),
        ("launchMode", json!("interactive")),
        ("writeScope", Value::Null),
        ("writeScope", json!({"version":2})),
        (
            "launchPolicy",
            json!({"approval":"never","sandbox":"workspace-write"}),
        ),
    ] {
        let mut invalid = valid.clone();
        invalid[key] = value;
        let runtime = RecordingRuntime::default();
        let response = handle_request_with_runtime_and_authority(
            "POST",
            "/sessions",
            temp.path(),
            None,
            Some(&invalid.to_string()),
            &runtime,
            RequestAuthority::OwnerLocalIpc,
        )?;
        assert_eq!(response.status, 400, "{}", response.body);
        assert!(runtime.launches.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn launch_policy_rejects_unknown_and_unsupported_authority() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    let file = project_root.join("not-a-directory.txt");
    std::fs::create_dir_all(&project_root)?;
    std::fs::write(&file, "fixture")?;
    let invalid_policies = [
        json!({"approval":"on-request","sandbox":"workspace-write"}),
        json!({"approval":"never","sandbox":"danger-full-access"}),
        json!({"approval":"never","sandbox":"workspace-write","extra":true}),
        json!({"approval":"never","sandbox":"workspace-write","addDirs":["relative/path"]}),
        json!({"approval":"never","sandbox":"workspace-write","addDirs":[file]}),
        json!({"approval":"never","sandbox":"workspace-write","addDirs":[" "]}),
    ];

    for launch_policy in invalid_policies {
        let runtime = RecordingRuntime::default();
        let body = json!({
            "projectRoot": project_root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "launchPolicy": launch_policy,
            "prompt": "write an artifact"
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
        assert!(
            response.body.contains("invalid_request"),
            "{}",
            response.body
        );
        assert!(runtime.launches.borrow().is_empty());
    }

    for (harness, launch_mode) in [("claude", "nonInteractive"), ("codex", "interactive")] {
        let runtime = RecordingRuntime::default();
        let body = json!({
            "projectRoot": project_root,
            "harness": harness,
            "launchMode": launch_mode,
            "launchPolicy": {"approval":"never","sandbox":"workspace-write"},
            "prompt": "write an artifact"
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
        assert!(
            response.body.contains("Codex nonInteractive"),
            "{}",
            response.body
        );
        assert!(runtime.launches.borrow().is_empty());
    }

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    assert!(store::list_sessions(&conn)?.is_empty());
    Ok(())
}

#[test]
fn launch_request_accepts_resume_conversation_hint() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "follow up",
        "conversation": {"mode": "resume", "id": "abc-123"}
    })
    .to_string();

    handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(
        runtime.launches.borrow()[0].conversation,
        Some(ConversationHint::Resume {
            id: "abc-123".to_string()
        })
    );
    Ok(())
}

#[test]
fn launch_request_persists_conversation_id_on_the_session_row() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "hi",
        "conversation": {"mode": "init", "id": "abc-123"},
        "conversationId": "abc-123"
    })
    .to_string();

    handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(
        runtime.launches.borrow()[0].conversation_id.as_deref(),
        Some("abc-123")
    );

    // And it round-trips through the session list payload too.
    let list = handle_request("GET", "/sessions", temp_dir.path(), None)?;
    assert!(
        list.body.contains(r#""conversation_id":"abc-123""#),
        "list response should expose conversation_id, got: {}",
        list.body
    );
    Ok(())
}

#[test]
fn launch_request_treats_missing_conversation_id_as_null() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "hi"
    })
    .to_string();

    handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert!(runtime.launches.borrow()[0].conversation_id.is_none());
    Ok(())
}

#[test]
fn launch_request_with_malformed_conversation_mode_returns_400_not_daemon_crash(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "hi",
        "conversation": {"mode": "forge", "id": "abc"}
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

    // Must be a structured 400 — bubbling the error up to the
    // daemon's accept loop would take the daemon down.
    assert_eq!(response.status, 400);
    assert!(
        response.body.contains("conversation.mode"),
        "expected body to mention conversation.mode, got: {}",
        response.body
    );
    assert!(
        response.body.contains("invalid_request"),
        "expected structured `invalid_request` code, got: {}",
        response.body
    );
    assert!(runtime.launches.borrow().is_empty());
    Ok(())
}

#[test]
fn independent_launch_commits_and_returns_the_writer_before_execution() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let path = store_path(home.path());
    let project_root = home.path().join("repo");
    std::fs::create_dir(&project_root)?;
    let body = json!({"projectRoot":project_root,"harness":"codex","prompt":"hello"}).to_string();
    let writer = store::registration::RegistrationWriter::default();
    for cancel in [false, true] {
        let mut observed = None;
        let response = launch_session_with_executor(
            home.path(),
            Some(&body),
            RequestAuthority::OwnerLocalIpc,
            Some(&writer),
            &mut |launch, _lease| {
                // An independent reader must see the commit before the
                // runtime starts. The same writer must be available too.
                let reader =
                    store::open_existing_store_read_only(&path)?.context("missing database")?;
                assert_eq!(
                    store::get_session(&reader, &launch.id)?.unwrap().status,
                    "running"
                );
                writer.with_connection(&path, |conn| {
                    // A TEMP trigger only observes updates on this connection.
                    conn.execute_batch(
                        "CREATE TEMP TABLE IF NOT EXISTS cleanup(id TEXT);
                        CREATE TEMP TRIGGER IF NOT EXISTS see_cleanup AFTER UPDATE ON sessions
                        BEGIN INSERT INTO cleanup VALUES (NEW.id); END;",
                    )?;
                    if cancel {
                        store::update_session_status_if_current(
                            conn,
                            &launch.id,
                            "running",
                            "killed",
                            None,
                            &current_timestamp(),
                        )?;
                    }
                    Ok(())
                })?;
                observed = Some(launch.id.clone());
                anyhow::bail!("fixture launch failed")
            },
        )?;
        assert_eq!(response.status, 500);
        assert!(response.body.contains("launch_failed"));
        writer.with_connection(&path, |conn| {
            let count: i64 = conn.query_row(
                "SELECT COUNT(*) FROM cleanup WHERE id=?1",
                [observed.as_ref().unwrap()],
                |row| row.get(0),
            )?;
            assert_eq!(count, 1);
            Ok(())
        })?;
        let conn = store::open_store(&path)?;
        let row = store::get_session(&conn, &observed.context("runtime did not run")?)?.unwrap();
        assert_eq!(row.status, if cancel { "killed" } else { "failed" });
    }
    Ok(())
}

#[test]
fn launch_request_runtime_failure_returns_500_and_marks_session_failed() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = FailingLaunchRuntime;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello"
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
    let sessions = handle_request("GET", "/sessions", temp_dir.path(), None)?;

    // Must be a structured response — propagating Err would crash
    // the daemon's accept loop.
    assert_eq!(response.status, 500);
    assert!(
        response.body.contains("launch_failed"),
        "expected structured `launch_failed` code, got: {}",
        response.body
    );
    assert!(
        response.body.contains("launch failed"),
        "expected runtime error message in the body, got: {}",
        response.body
    );
    assert!(sessions.body.contains(r#""status":"failed""#));
    Ok(())
}

#[test]
fn launch_failure_does_not_overwrite_a_concurrent_killed_status() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let launched_id = std::sync::Arc::new(Mutex::new(None));
    let runtime = CancelWinningLaunchRuntime {
        coven_home: temp_dir.path().to_path_buf(),
        launched_id: std::sync::Arc::clone(&launched_id),
    };
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "large prompt"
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
    assert_eq!(response.status, 500);
    let launched_id = launched_id
        .lock()
        .unwrap()
        .clone()
        .context("runtime observed generated launch id")?;
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let session = store::get_session(&conn, &launched_id)?.context("launch row remains present")?;
    assert_eq!(session.status, "killed");
    Ok(())
}

#[test]
fn launch_request_rejects_missing_required_fields() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let runtime = RecordingRuntime::default();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions",
        temp_dir.path(),
        None,
        Some(r#"{"harness":"codex"}"#),
        &runtime,
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains("projectRoot"));
    assert!(response.body.contains("invalid_request"));
    assert!(runtime.launches.borrow().is_empty());
    Ok(())
}

#[test]
fn input_request_invokes_live_runtime_hook() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = RecordingRuntime::default();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello coven"}"#),
        &runtime,
    )?;

    assert_eq!(response.status, 202);
    assert_eq!(
        runtime.inputs.borrow().as_slice(),
        &["session-1:hello coven"]
    );
    Ok(())
}

#[test]
fn launch_request_with_unknown_harness_returns_400_upfront_no_session_row() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    // A synthetic id no adapter would declare: `hermes` (the previous
    // fixture) is a real installable adapter, so it *is* configured on
    // machines with local adapter recipes and the test would flake.
    let body = json!({
        "projectRoot": project_root,
        "harness": "no-such-harness-xyzzy",
        "launchMode": "nonInteractive",
        "prompt": "hello"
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

    assert_eq!(response.status, 400);
    assert!(
        response
            .body
            .contains("unsupported harness `no-such-harness-xyzzy`"),
        "expected unsupported-harness validation message, got: {}",
        response.body
    );
    assert!(
        response
            .body
            .contains(crate::harness::EXTERNAL_ADAPTER_MANIFEST_ENV),
        "expected external adapter manifest guidance, got: {}",
        response.body
    );
    assert!(
        runtime.launches.borrow().is_empty(),
        "runtime must not be invoked for an unsupported harness"
    );
    // And no session row should have been inserted.
    let sessions = handle_request("GET", "/sessions", temp_dir.path(), None)?;
    assert!(
        sessions.body.contains("[]"),
        "no session row should exist after a 400-rejected launch, got: {}",
        sessions.body
    );
    Ok(())
}

#[test]
fn input_request_with_missing_data_field_returns_400_not_500() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"foo":"bar"}"#),
    )?;

    assert_eq!(response.status, 400);
    assert!(
        response.body.contains("invalid_request"),
        "missing `data` is a client error, expected 400 invalid_request, got: {}",
        response.body
    );
    assert!(
        response.body.contains("`data`"),
        "expected the message to name the missing field, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn input_request_with_non_string_data_field_returns_400_not_500() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data": 42}"#),
    )?;

    assert_eq!(response.status, 400);
    assert!(
        response.body.contains("invalid_request"),
        "non-string `data` is a client error, expected 400 invalid_request, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn input_request_with_malformed_body_returns_400_not_daemon_crash() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    let response = handle_request_with_body(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some("{ not json"),
    )?;

    assert_eq!(response.status, 400);
    assert!(
        response.body.contains("invalid_request"),
        "expected structured `invalid_request` code, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn input_request_not_live_runtime_error_routes_to_409_via_typed_downcast() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    struct NotLiveRuntime;
    impl SessionRuntime for NotLiveRuntime {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }
        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Err(anyhow::Error::new(crate::daemon::NotLiveError {
                session_id: "session-1".to_string(),
            }))
        }
        fn kill_session(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }
    let runtime = NotLiveRuntime;

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hi"}"#),
        &runtime,
    )?;

    assert_eq!(response.status, 409);
    assert!(
        response.body.contains("session_not_live"),
        "typed NotLiveError must route to 409 session_not_live, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn input_request_runtime_failure_returns_500_not_daemon_crash() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    // Runtime that fails send_input with a non-"not live" message
    // — we want the daemon to surface it as a structured 500
    // instead of bubbling it to serve_next_connection's `?`.
    struct FailingInput;
    impl SessionRuntime for FailingInput {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }
        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Err(anyhow::anyhow!("simulated send_input failure"))
        }
        fn kill_session(&self, _: &str) -> Result<()> {
            Ok(())
        }
    }
    let runtime = FailingInput;

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
        &runtime,
    )?;

    assert_eq!(response.status, 500);
    assert!(
        response.body.contains("send_input_failed"),
        "expected structured `send_input_failed` code, got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn kill_request_runtime_failure_returns_500_not_daemon_crash() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;

    struct FailingKill;
    impl SessionRuntime for FailingKill {
        fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
            Ok(())
        }
        fn send_input(&self, _: &str, _: &Value) -> Result<()> {
            Ok(())
        }
        fn kill_session(&self, _: &str) -> Result<()> {
            Err(anyhow::anyhow!("native wait exceeded stop budget"))
                .context("simulated kill_session failure")
        }
    }
    let runtime = FailingKill;

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/kill",
        temp_dir.path(),
        None,
        Some("{}"),
        &runtime,
    )?;

    assert_eq!(response.status, 500);
    assert!(
        response.body.contains("kill_failed"),
        "expected structured `kill_failed` code, got: {}",
        response.body
    );
    assert!(
        response.body.contains("simulated kill_session failure"),
        "{}",
        response.body
    );
    assert!(
        response.body.contains("native wait exceeded stop budget"),
        "{}",
        response.body
    );
    Ok(())
}

#[test]
fn kill_request_invokes_live_runtime_hook() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = RecordingRuntime::default();

    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/kill",
        temp_dir.path(),
        None,
        None,
        &runtime,
    )?;

    assert_eq!(response.status, 202);
    assert_eq!(runtime.kills.borrow().as_slice(), &["session-1"]);
    Ok(())
}

#[test]
fn input_and_kill_reject_completed_sessions_as_not_live() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session_with_status(temp_dir.path(), "session-1", "completed")?;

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
fn input_and_kill_reject_unknown_sessions() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let input = handle_request_with_body(
        "POST",
        "/sessions/missing/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
    )?;
    let kill = handle_request("POST", "/sessions/missing/kill", temp_dir.path(), None)?;

    assert_eq!(input.status, 404);
    assert_eq!(kill.status, 404);
    assert!(input.body.contains(r#""code":"session_not_found""#));
    assert!(kill.body.contains(r#""code":"session_not_found""#));
    Ok(())
}

/// Regression coverage for the `/sessions/` route-prefix bug: an opaque
/// session id that itself begins with `/sessions/` (e.g. a caller that
/// doubles the collection prefix, or a raw v1 id chosen adversarially)
/// must be treated as one structural id, never re-stripped down to a
/// shorter, unrelated, and possibly real session id. A real session
/// named "victim" is seeded so a retargeting bug would otherwise let
/// these requests silently act on it instead of 404ing.
#[test]
fn session_routes_do_not_retarget_a_real_session_via_repeated_prefix() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "victim")?;
    let wrapped_id = "/sessions/victim";
    let expected_detail = json!({ "sessionId": wrapped_id }).to_string();
    let expected_fragment = &expected_detail[1..expected_detail.len() - 1];

    // GET detail
    let detail = handle_request("GET", "/sessions//sessions/victim", temp_dir.path(), None)?;
    assert_eq!(detail.status, 404);
    assert!(detail.body.contains(r#""code":"session_not_found""#));
    assert!(detail.body.contains(expected_fragment));
    assert!(!detail.body.contains(r#""title":"hello from coven""#));

    // POST input
    let input = handle_request_with_body(
        "POST",
        "/sessions//sessions/victim/input",
        temp_dir.path(),
        None,
        Some(r#"{ "data": "ls\n" }"#),
    )?;
    assert_eq!(input.status, 404);
    assert!(input.body.contains(r#""code":"session_not_found""#));
    assert!(input.body.contains(expected_fragment));

    // POST kill
    let kill = handle_request(
        "POST",
        "/sessions//sessions/victim/kill",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(kill.status, 404);
    assert!(kill.body.contains(r#""code":"session_not_found""#));
    assert!(kill.body.contains(expected_fragment));

    // POST complete
    let complete = handle_request(
        "POST",
        "/sessions//sessions/victim/complete",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(complete.status, 404);
    assert!(complete.body.contains(r#""code":"session_not_found""#));
    assert!(complete.body.contains(expected_fragment));

    // GET events
    let events = handle_request(
        "GET",
        "/sessions//sessions/victim/events",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(events.status, 404);
    assert!(events.body.contains(r#""code":"session_not_found""#));
    assert!(events.body.contains(expected_fragment));

    // GET handoffs (list)
    let handoffs = handle_request(
        "GET",
        "/sessions//sessions/victim/handoffs",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(handoffs.status, 404);
    assert!(handoffs.body.contains(r#""code":"session_not_found""#));
    assert!(handoffs.body.contains(expected_fragment));

    // POST handoff claim (nested route). A well-formed request body is
    // required to get past request validation to the not-found check.
    let claim = handle_request_with_body(
        "POST",
        "/sessions//sessions/victim/handoffs/some-handoff/claim",
        temp_dir.path(),
        None,
        Some(
            &json!({
                "expectedGeneration": 1,
                "claimant": "tester",
                "idempotencyKey": "key-1",
                "destinationWorkspace": {
                    "repositoryId": null,
                    "commit": null,
                    "branch": null,
                    "dirty": false,
                    "touchedFiles": [],
                    "portable": true,
                }
            })
            .to_string(),
        ),
    )?;
    assert_eq!(claim.status, 404);
    assert!(claim.body.contains(r#""code":"handoff_not_found""#));

    // GET artifact (nested route). Raw artifact persistence is disabled
    // by default, so this fails closed on that gate before the session
    // lookup — but the id in the failure details must still be the
    // preserved, unretargeted wrapped id.
    let artifact = handle_request(
        "GET",
        "/sessions//sessions/victim/artifacts/some-artifact?raw=1",
        temp_dir.path(),
        None,
    )?;
    assert_eq!(artifact.status, 403);
    assert!(artifact.body.contains(r#""code":"raw_artifacts_disabled""#));
    assert!(artifact.body.contains(expected_fragment));

    Ok(())
}

/// A leading slash embedded in the raw remainder (i.e. the id begins
/// with `/`) must also survive intact rather than being consumed by a
/// prefix-trim pass.
#[test]
fn session_detail_preserves_a_leading_slash_in_the_raw_remainder() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/sessions//leading-slash-id", temp_dir.path(), None)?;
    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""sessionId":"/leading-slash-id""#));
    Ok(())
}

#[test]
fn failed_input_boundary_restores_truncation_episode() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let mut runtime =
        WriterBackedRuntime::new(crate::event_writer::EventWriter::start_with_capacity(
            temp_dir.path().to_path_buf(),
            crate::event_writer::RESERVED_CRITICAL_BYTES + 1024,
        )?);
    runtime.input_output = Some("b".repeat(3072));
    runtime.input_error = Some("simulated input transport failure");

    assert!(!runtime
        .writer
        .record_output("session-1", "a".repeat(2048))?);
    let response = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
        &runtime,
    )?;
    assert_eq!(response.status, 500);
    assert!(response.body.contains(r#""code":"send_input_failed""#));

    assert!(runtime
        .writer
        .record_output("session-1", "recovered".to_string())?);
    runtime.writer.record_exit(
        "session-1",
        crate::pty_runner::PtyRunResult {
            status: "completed",
            exit_code: Some(0),
        },
    )?;

    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    let events = crate::store::list_events(&conn, "session-1")?;
    assert_eq!(
        events
            .iter()
            .map(|event| event.kind.as_str())
            .collect::<Vec<_>>(),
        ["output_truncated", "output", "exit"]
    );
    let marker: Value = serde_json::from_str(&events[0].payload_json)?;
    assert_eq!(marker["droppedEvents"], 2);
    assert_eq!(marker["droppedBytes"], 5120);
    assert!(!events.iter().any(|event| event.kind == "input"));
    Ok(())
}

#[test]
fn raw_external_session_ids_round_trip_through_nested_session_routes() -> anyhow::Result<()> {
    let (temp, workspace) = portable_handoff_fixture()?;
    std::fs::write(
        temp.path().join("privacy.toml"),
        "persist_raw_artifacts = true\n",
    )?;
    let cases = ["engine/42", "engine%2F42"];

    for (index, session_id) in cases.into_iter().enumerate() {
        let registration = json!({
            "id": session_id,
            "projectRoot": temp.path().join("repo").to_string_lossy(),
            "harness": "engine",
        })
        .to_string();
        let registered = handle_request_with_body(
            "POST",
            "/api/v1/sessions/external",
            temp.path(),
            None,
            Some(&registration),
        )?;
        assert_eq!(
            registered.status, 201,
            "registration failed for {session_id:?}: {}",
            registered.body
        );

        let mut packet = handoff_packet();
        packet["meta"]["sessionId"] = Value::String(session_id.to_owned());
        let offered = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/handoffs"),
            temp.path(),
            None,
            Some(&packet.to_string()),
        )?;
        assert_eq!(
            offered.status, 201,
            "handoff creation failed for {session_id:?}: {}",
            offered.body
        );
        let offered: Value = serde_json::from_str(&offered.body)?;
        let handoff_id = offered["handoff"]["id"].as_str().unwrap();
        let generation = offered["handoff"]["generation"].as_i64().unwrap();
        let claim = json!({
            "expectedGeneration": generation,
            "claimant": format!("device:{index}"),
            "idempotencyKey": format!("claim:{index}"),
            "destinationWorkspace": workspace,
        });
        let claimed = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/handoffs/{handoff_id}/claim"),
            temp.path(),
            None,
            Some(&claim.to_string()),
        )?;
        assert_eq!(
            claimed.status, 200,
            "handoff claim failed for {session_id:?}: {}",
            claimed.body
        );
        let acknowledged = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/handoffs/{handoff_id}/ack"),
            temp.path(),
            None,
            Some(&json!({ "claimant": format!("device:{index}") }).to_string()),
        )?;
        assert_eq!(
            acknowledged.status, 200,
            "handoff acknowledgement failed for {session_id:?}: {}",
            acknowledged.body
        );
        let continued = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/handoffs/{handoff_id}/continuations"),
            temp.path(),
            None,
            Some(&json!({ "destination": format!("device:{index}") }).to_string()),
        )?;
        assert_eq!(
            continued.status, 201,
            "handoff continuation failed for {session_id:?}: {}",
            continued.body
        );
        let continued: Value = serde_json::from_str(&continued.body)?;
        assert_eq!(continued["provenance"]["sourceSessionId"], session_id);

        let event_id = format!("event-nested-route-{index}");
        let artifact_id = format!("artifact-{index}%2Fraw");
        let kind = "input";
        let plaintext = json!({ "secret": format!("nested-route-{index}") }).to_string();
        let encrypted = SensitiveArtifactStore::load(temp.path())?.encrypt(
            session_id,
            &event_id,
            kind,
            plaintext.as_bytes(),
        )?;
        let conn = store::open_store(&store_path(temp.path()))?;
        store::insert_event(
            &conn,
            &store::EventRecord {
                seq: 0,
                id: event_id.clone(),
                session_id: session_id.to_owned(),
                kind: kind.to_owned(),
                payload_json: r#"{"secret":"[REDACTED]"}"#.to_owned(),
                created_at: "2026-08-16T00:00:00Z".to_owned(),
            },
        )?;
        store::insert_sensitive_artifact(
            &conn,
            &store::SensitiveArtifactRecord {
                id: artifact_id.clone(),
                session_id: session_id.to_owned(),
                event_id,
                kind: kind.to_owned(),
                nonce: encrypted.nonce,
                ciphertext: encrypted.ciphertext,
                created_at: "2026-08-16T00:00:00Z".to_owned(),
                expires_at: "9999-01-01T00:00:00Z".to_owned(),
            },
        )?;
        drop(conn);
        let artifact = handle_request(
            "GET",
            &format!("/api/v1/sessions/{session_id}/artifacts/{artifact_id}?raw=1"),
            temp.path(),
            None,
        )?;
        assert_eq!(
            artifact.status, 200,
            "artifact access failed for {session_id:?}: {}",
            artifact.body
        );
        let artifact: Value = serde_json::from_str(&artifact.body)?;
        assert_eq!(artifact["sessionId"], session_id);
        assert_eq!(artifact["artifactId"], artifact_id);
    }
    Ok(())
}

#[test]
fn percent_sequences_in_nested_session_routes_remain_literal_v1_bytes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let raw_session_ids = ["engine%", "engine%2", "engine%GG", "%FF"];

    for session_id in raw_session_ids {
        let routes = [
            (
                format!("/api/v1/sessions/{session_id}/handoffs/handoff%252Fid/claim"),
                json!({
                    "expectedGeneration": 1,
                    "claimant": "device:test",
                    "idempotencyKey": "claim:test",
                    "destinationWorkspace": {
                        "repositoryId": null,
                        "commit": null,
                        "branch": null,
                        "dirty": false,
                        "touchedFiles": [],
                        "portable": false,
                    },
                })
                .to_string(),
            ),
            (
                format!("/api/v1/sessions/{session_id}/handoffs/handoff%252Fid/ack"),
                json!({ "claimant": "device:test" }).to_string(),
            ),
            (
                format!("/api/v1/sessions/{session_id}/handoffs/handoff%252Fid/continuations"),
                json!({ "destination": "device:test" }).to_string(),
            ),
        ];
        for (route, body) in routes {
            let response =
                handle_request_with_body("POST", &route, temp.path(), None, Some(&body))?;
            assert_eq!(
                response.status, 404,
                "literal v1 handoff route changed meaning for {session_id:?}: {route}: {}",
                response.body
            );
            let body: Value = serde_json::from_str(&response.body)?;
            assert_eq!(body["error"]["code"], "handoff_not_found");
        }

        let artifact = handle_request(
            "GET",
            &format!("/api/v1/sessions/{session_id}/artifacts/artifact%252Fid?raw=1"),
            temp.path(),
            None,
        )?;
        assert_eq!(
            artifact.status, 403,
            "literal v1 artifact route changed meaning for {session_id:?}: {}",
            artifact.body
        );
        let body: Value = serde_json::from_str(&artifact.body)?;
        assert_eq!(body["error"]["code"], "raw_artifacts_disabled");
    }
    Ok(())
}

#[test]
fn post_cast_without_target_idempotently_uses_cockpit_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let body = json!({ "code": "/status" });
    for _ in 0..3 {
        let response =
            handle_request_with_body("POST", "/api/v1/cast", home, None, Some(&body.to_string()))?;
        assert_eq!(response.status, 202);
    }
    // Only one __cockpit__ row should exist; all three casts land as events on it.
    let conn = store::open_store(&store_path(home))?;
    let sessions = store::list_sessions(&conn)?;
    let cockpit_count = sessions.iter().filter(|s| s.id == "__cockpit__").count();
    assert_eq!(
        cockpit_count, 1,
        "expected exactly one __cockpit__ session row"
    );
    Ok(())
}

#[test]
fn get_overview_validates_closed_sessions_but_excludes_archives() -> Result<()> {
    let home = tempfile::tempdir()?;
    let conn = store::open_store(&store_path(home.path()))?;
    conn.execute_batch(
        "INSERT INTO sessions
            (id, project_root, harness, title, status, created_at, updated_at, archived_at, labels)
         VALUES
            ('live', '/tmp', 'fixture', 't', 'active', 'a', 'a', NULL, NULL),
            ('closed', '/tmp', 'fixture', 't', 'ended', 'b', 'b', NULL, NULL),
            ('hidden', '/tmp', 'fixture', 't', 'running', 'c', 'c', 'd', 'invalid')",
    )?;
    let response = overview_response(home.path())?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["open_sessions"], 1);
    assert_eq!(body["active_familiars"], 0);

    conn.execute(
        "UPDATE sessions SET labels = 'invalid' WHERE id = 'closed'",
        [],
    )?;
    assert!(overview_response(home.path()).is_err());
    conn.execute(
        "UPDATE sessions SET labels = NULL, execution_binding_json = 'invalid' WHERE id = 'closed'",
        [],
    )?;
    assert!(overview_response(home.path()).is_err());
    Ok(())
}

#[test]
fn get_overview_returns_session_count_and_zeroed_unknowns() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let conn = store::open_store(&store_path(home))?;
    for id in ["s1", "s2", "s3"] {
        let now = "2026-01-01T00:00:00Z";
        let status = if id == "s3" { "ended" } else { "running" };
        store::insert_session(
            &conn,
            &store::SessionRecord {
                id: id.into(),
                project_root: "/tmp".into(),
                harness: "claude".into(),
                title: "t".into(),
                status: status.into(),
                exit_code: None,
                archived_at: None,
                created_at: now.into(),
                updated_at: now.into(),
                conversation_id: None,
                familiar_id: None,
                execution_binding: None,
                labels: Vec::new(),
                visibility: "private".to_string(),
                external: false,
                transcript_path: None,
            },
        )?;
    }
    drop(conn);

    let response = handle_request("GET", "/api/v1/overview", home, None)?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["open_sessions"], 2);
    assert_eq!(body["active_familiars"], 0);
    assert_eq!(body["skills_count"], 0);
    Ok(())
}

#[test]
fn identity_predicate_refuses_incomplete_materialized_target_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let workspace = seed_identity_predicate_familiar(temp.path())?;
    let config = ward::WardConfig::load(&workspace)?.context("fixture Ward exists")?;
    let edits = [ward::FileEdit::new(
        "identity-alias.md",
        "# IDENTITY.md - Another Familiar\n",
    )];
    let context = crate::ward_identity::candidate_identity_context(
        temp.path(),
        "sage",
        &workspace,
        &config,
        &edits,
        &ward::Authorization::unsigned(),
        Some(&[]),
    );
    assert!(crate::ward_identity::candidate_rejection(&config, context.as_ref())?.is_some());
    Ok(())
}

#[test]
fn register_external_session_race_keeps_one_winner_across_runtime_restart() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    let runtime = crate::daemon::LiveSessionRuntime::default();
    let clients = 8;
    let ready = std::sync::Barrier::new(clients);
    let register = |runtime: &crate::daemon::LiveSessionRuntime, index: usize| {
        let body = json!({
            "id": "external-race",
            "projectRoot": home.path(),
            "harness": "engine",
            "title": format!("client-{index}"),
        })
        .to_string();
        handle_request_with_runtime(
            "POST",
            "/api/v1/sessions/external",
            home.path(),
            None,
            Some(&body),
            runtime,
        )
    };
    let replies = std::thread::scope(|scope| {
        let threads = (0..clients)
            .map(|index| {
                let ready = &ready;
                let runtime = &runtime;
                scope.spawn(move || {
                    ready.wait();
                    register(runtime, index)
                })
            })
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .map(|thread| thread.join().expect("registration worker"))
            .collect::<anyhow::Result<Vec<_>>>()
    })?;
    assert_eq!(replies.iter().filter(|r| r.status == 201).count(), 1);
    assert_eq!(
        replies.iter().filter(|r| r.status == 200).count(),
        clients - 1
    );
    for reply in &replies {
        assert_eq!(reply.body, replies[0].body);
    }
    drop(runtime);
    let retry = register(&crate::daemon::LiveSessionRuntime::default(), clients)?;
    assert_eq!(retry.status, 200);
    assert_eq!(retry.body, replies[0].body);
    Ok(())
}

#[test]
fn register_external_session_returns_201_with_external_flag() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({
        "id": "engine-sess-abc",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "Engine TUI session",
        "transcriptPath": "/tmp/engine-sess-abc.jsonl"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["id"], "engine-sess-abc");
    assert_eq!(record["status"], "running");
    assert_eq!(record["external"], true);
    assert_eq!(record["transcript_path"], "/tmp/engine-sess-abc.jsonl");

    // Verify idempotency: a second POST with the same id returns 200, not 201.
    let response2 = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;
    assert_eq!(
        response2.status, 200,
        "idempotent re-register should return 200"
    );

    Ok(())
}

#[test]
fn v1_session_routes_keep_raw_remainders_and_percent_bytes_distinct() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    for session_id in ["engine/42", "engine%2F42"] {
        let registration = json!({
            "id": session_id,
            "projectRoot": temp.path().to_string_lossy(),
            "harness": "engine",
        })
        .to_string();
        let registered = handle_request_with_body(
            "POST",
            "/api/v1/sessions/external",
            temp.path(),
            None,
            Some(&registration),
        )?;
        assert_eq!(registered.status, 201, "register {session_id:?}");

        let detail = handle_request(
            "GET",
            &format!("/api/v1/sessions/{session_id}"),
            temp.path(),
            None,
        )?;
        assert_eq!(detail.status, 200, "detail {session_id:?}: {}", detail.body);
        let detail: serde_json::Value = serde_json::from_str(&detail.body)?;
        assert_eq!(detail["id"], session_id);

        let input = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/input"),
            temp.path(),
            None,
            Some(r#"{"data":"hello"}"#),
        )?;
        assert_eq!(input.status, 202, "input {session_id:?}: {}", input.body);

        let nested_events = handle_request(
            "GET",
            &format!("/api/v1/sessions/{session_id}/events"),
            temp.path(),
            None,
        )?;
        assert_eq!(
            nested_events.status, 200,
            "nested events {session_id:?}: {}",
            nested_events.body
        );

        let events = handle_request(
            "GET",
            &format!("/api/v1/events?sessionId={session_id}"),
            temp.path(),
            None,
        )?;
        assert_eq!(events.status, 200, "events {session_id:?}: {}", events.body);

        let kill = handle_request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/kill"),
            temp.path(),
            None,
        )?;
        assert_eq!(kill.status, 422, "kill {session_id:?}: {}", kill.body);

        let completed = handle_request_with_body(
            "POST",
            &format!("/api/v1/sessions/{session_id}/complete"),
            temp.path(),
            None,
            Some(r#"{"exitCode":0}"#),
        )?;
        assert_eq!(
            completed.status, 200,
            "complete {session_id:?}: {}",
            completed.body
        );
    }
    Ok(())
}

#[test]
fn external_session_registration_rejects_empty_ids() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    for session_id in ["", " \t "] {
        let registration = json!({
            "id": session_id,
            "projectRoot": temp.path().to_string_lossy(),
            "harness": "engine",
        })
        .to_string();

        let response = handle_request_with_body(
            "POST",
            "/api/v1/sessions/external",
            temp.path(),
            None,
            Some(&registration),
        )?;
        assert_eq!(
            response.status, 400,
            "unsafe external session id was registered: {session_id:?}"
        );
    }
    Ok(())
}

#[test]
fn external_session_rejects_execution_binding() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({
        "id": "engine-sess-bound",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "executionBinding": root_binding("sage"),
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding"],
    )?;
    let conn = store::open_store(&store_path(temp.path()))?;
    assert!(
        store::get_session(&conn, "engine-sess-bound")?.is_none(),
        "a rejected external registration must not insert a session row"
    );

    Ok(())
}

#[test]
fn register_external_session_persists_valid_labels() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let labels = json!(["source:psyche-build", "ui.native"]);
    let body = json!({
        "id": "psyche-session-labeled",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build",
        "labels": labels
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["labels"], labels);

    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "psyche-session-labeled")?
        .expect("registered session should be persisted");
    assert_eq!(stored.labels, vec!["source:psyche-build", "ui.native"]);
    Ok(())
}

#[test]
fn register_external_session_accepts_inclusive_label_bounds() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let mut labels = vec!["a".repeat(64), "ui.native_source:psyche-build".to_string()];
    labels.extend((0..14).map(|index| format!("label-{index}")));
    assert_eq!(labels[0].len(), 64);
    assert_eq!(labels.len(), 16);
    let body = json!({
        "id": "psyche-session-label-boundaries",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build",
        "labels": labels
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["labels"], json!(labels));

    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "psyche-session-label-boundaries")?
        .expect("registered session should be persisted");
    assert_eq!(stored.labels, labels);
    Ok(())
}

#[test]
fn register_external_session_defaults_missing_labels_to_empty() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({
        "id": "psyche-session-no-labels",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["labels"], json!([]));

    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "psyche-session-no-labels")?
        .expect("registered session should be persisted");
    assert!(stored.labels.is_empty());
    Ok(())
}

#[test]
fn register_external_session_accepts_empty_labels() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({
        "id": "psyche-session-empty-labels",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build",
        "labels": []
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["labels"], json!([]));

    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "psyche-session-empty-labels")?
        .expect("registered session should be persisted");
    assert!(stored.labels.is_empty());
    Ok(())
}

#[test]
fn register_external_session_rejects_invalid_labels() -> anyhow::Result<()> {
    let cases = [
        ("string", json!("source:psyche-build")),
        ("non-string member", json!(["valid", 1])),
        ("empty label", json!([""])),
        ("illegal space", json!(["source:psyche build"])),
        ("non-ASCII", json!(["source:psyché"])),
        ("65-byte label", json!(["a".repeat(65)])),
        (
            "duplicate",
            json!(["source:psyche-build", "source:psyche-build"]),
        ),
        (
            "17 labels",
            json!((0..17)
                .map(|index| format!("label-{index}"))
                .collect::<Vec<_>>()),
        ),
    ];

    for (index, (name, labels)) in cases.into_iter().enumerate() {
        let temp = tempfile::tempdir()?;
        let body = json!({
            "id": format!("psyche-session-invalid-{index}"),
            "projectRoot": temp.path().to_string_lossy(),
            "harness": "psyche-build",
            "labels": labels
        })
        .to_string();

        let response = handle_request_with_body(
            "POST",
            "/api/v1/sessions/external",
            temp.path(),
            None,
            Some(&body),
        )?;

        assert_eq!(response.status, 400, "case {name}: {}", response.body);
        let body: serde_json::Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "invalid_request", "case {name}");
    }
    Ok(())
}

#[test]
fn register_external_session_idempotency_retains_original_labels() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let first = json!({
        "id": "psyche-session-idempotent-labels",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build",
        "labels": ["source:psyche-build"]
    })
    .to_string();
    let second = json!({
        "id": "psyche-session-idempotent-labels",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "psyche-build",
        "labels": ["source:foreign"]
    })
    .to_string();

    let first_response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&first),
    )?;
    assert_eq!(first_response.status, 201);

    let second_response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&second),
    )?;
    assert_eq!(second_response.status, 200);
    let record: serde_json::Value = serde_json::from_str(&second_response.body)?;
    assert_eq!(record["labels"], json!(["source:psyche-build"]));

    let conn = store::open_store(&store_path(temp.path()))?;
    let stored = store::get_session(&conn, "psyche-session-idempotent-labels")?
        .expect("registered session should be persisted");
    assert_eq!(stored.labels, vec!["source:psyche-build"]);
    Ok(())
}

#[test]
fn register_external_session_empty_title_defaults_to_external_session() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    // Empty string title should fall back to "External session".
    let body_empty = json!({
        "id": "engine-sess-empty-title",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": ""
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body_empty),
    )?;
    assert_eq!(response.status, 201, "unexpected body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        record["title"], "External session",
        "empty title should default to \"External session\""
    );

    // Whitespace-only title should also fall back to "External session".
    let body_ws = json!({
        "id": "engine-sess-ws-title",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "   "
    })
    .to_string();
    let response_ws = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&body_ws),
    )?;
    assert_eq!(
        response_ws.status, 201,
        "unexpected body: {}",
        response_ws.body
    );
    let record_ws: serde_json::Value = serde_json::from_str(&response_ws.body)?;
    assert_eq!(
        record_ws["title"], "External session",
        "whitespace-only title should default to \"External session\""
    );

    Ok(())
}

#[test]
fn complete_external_session_with_exit_0_marks_completed() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    // Register the session first.
    let reg_body = json!({
        "id": "engine-sess-complete",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "will complete"
    })
    .to_string();
    handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&reg_body),
    )?;

    // Complete with exitCode 0.
    let complete_body = json!({ "exitCode": 0 }).to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/engine-sess-complete/complete",
        temp.path(),
        None,
        Some(&complete_body),
    )?;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["status"], "completed");
    Ok(())
}

#[test]
fn complete_external_session_with_nonzero_exit_marks_failed() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    let reg_body = json!({
        "id": "engine-sess-fail",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "will fail"
    })
    .to_string();
    handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&reg_body),
    )?;

    let complete_body = json!({ "exitCode": 1 }).to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/engine-sess-fail/complete",
        temp.path(),
        None,
        Some(&complete_body),
    )?;

    assert_eq!(response.status, 200, "body: {}", response.body);
    let record: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(record["status"], "failed");
    Ok(())
}

#[test]
fn complete_unknown_session_returns_404() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/no-such-session-id/complete",
        temp.path(),
        None,
        Some(r#"{"exitCode": 0}"#),
    )?;

    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "session_not_found");
    Ok(())
}

#[test]
fn kill_external_session_returns_422() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    // Register an external session so it's in the store as running+external.
    let reg_body = json!({
        "id": "ext-kill-guard",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "external session"
    })
    .to_string();
    handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&reg_body),
    )?;

    let response = handle_request_with_runtime(
        "POST",
        "/api/v1/sessions/ext-kill-guard/kill",
        temp.path(),
        None,
        None,
        &NoopSessionRuntime,
    )?;

    assert_eq!(response.status, 422, "body: {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "external_session_not_killable");
    assert_eq!(body["error"]["details"]["sessionId"], "ext-kill-guard");
    Ok(())
}

#[test]
fn complete_non_external_session_returns_422() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    // Insert a daemon-managed (non-external) running session.
    insert_test_session(temp.path(), "daemon-sess")?;

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/daemon-sess/complete",
        temp.path(),
        None,
        Some(r#"{"exitCode": 0}"#),
    )?;

    assert_eq!(response.status, 422, "body: {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "not_external_session");
    assert_eq!(body["error"]["details"]["sessionId"], "daemon-sess");
    Ok(())
}

#[test]
fn register_external_session_conflicts_with_daemon_session_returns_409() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;

    // Insert a daemon-managed session with the id we're about to try to register.
    insert_test_session(temp.path(), "shared-id")?;

    let reg_body = json!({
        "id": "shared-id",
        "projectRoot": temp.path().to_string_lossy(),
        "harness": "engine",
        "title": "should conflict"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/sessions/external",
        temp.path(),
        None,
        Some(&reg_body),
    )?;

    assert_eq!(response.status, 409, "body: {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "session_id_conflict");
    assert_eq!(body["error"]["details"]["sessionId"], "shared-id");
    Ok(())
}
