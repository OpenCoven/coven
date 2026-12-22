use super::*;
use crate::api_routes::{COVEN_API_ROUTE_VERSION, SUPPORTED_API_ROUTE_VERSIONS};

#[test]
fn doctor_api_boundary_missing_store_is_not_created() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("PRIVATE_missing_home");
    let response = doctor_boundary_request(&home, RequestAuthority::OwnerLocalIpc)?;
    assert_eq!(response.status, 400, "{}", response.body);
    assert!(!home.exists());
    assert!(!response.body.contains("PRIVATE_missing_home"));
    assert!(response
        .body
        .contains("Automation doctor observation unavailable."));
    Ok(())
}

#[test]
fn doctor_api_boundary_open_failure_is_sanitized_and_tcp_rejects_first() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("PRIVATE_blocked_home");
    std::fs::write(&home, b"not a directory")?;
    let owner = doctor_boundary_request(&home, RequestAuthority::OwnerLocalIpc)?;
    assert_eq!(owner.status, 400, "{}", owner.body);
    assert!(!owner.body.contains("PRIVATE_blocked_home"));
    assert!(owner
        .body
        .contains("Automation doctor observation unavailable."));
    let tcp = doctor_boundary_request(&home, RequestAuthority::Tcp)?;
    assert_eq!(tcp.status, 403, "{}", tcp.body);
    assert!(!tcp.body.contains("PRIVATE_blocked_home"));
    assert_eq!(std::fs::read(&home)?, b"not a directory");
    Ok(())
}

#[cfg(unix)]
#[test]
fn doctor_api_boundary_preserves_permissions_and_uncached_schema() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for initialized in [false, true] {
        let root = tempfile::tempdir()?;
        let home = root.path();
        let path = store_path(home);
        if initialized {
            drop(store::open_store(&path)?);
        } else {
            // Bypass initialization and its process cache. An unsupported
            // schema must report missing evidence without silently migrating it.
            let conn = rusqlite::Connection::open(&path)?;
            conn.execute_batch(
                "CREATE TABLE private_sentinel(value TEXT); PRAGMA user_version=7;",
            )?;
        }
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o750))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640))?;
        let before = std::fs::read(&path)?;
        let response = doctor_boundary_request(home, RequestAuthority::OwnerLocalIpc)?;
        assert_eq!(response.status, 200, "{}", response.body);
        if !initialized {
            let value: Value = serde_json::from_str(&response.body)?;
            let store = value["result"]["observations"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["category"] == "store")
                .unwrap();
            assert_eq!(store["facts"]["missing_required_schema_objects"], 73);
            assert!(store["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap == "contract_migration_store_unavailable"));
        }
        assert_eq!(std::fs::metadata(home)?.permissions().mode() & 0o777, 0o750);
        assert_eq!(
            std::fs::metadata(&path)?.permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(std::fs::read(&path)?, before);
    }
    Ok(())
}

#[test]
fn routes_health_request_to_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let daemon = DaemonStatus {
        pid: 12345,
        started_at: "2026-04-27T10:00:00Z".to_string(),
        socket: temp_dir
            .path()
            .join("coven.sock")
            .to_string_lossy()
            .into_owned(),
        process_creation_time: None,
    };

    let response = handle_request("GET", "/health", temp_dir.path(), Some(daemon))?;

    assert_eq!(response.status, 200);
    assert_eq!(response.content_type, "application/json");
    assert!(response.body.contains(r#""ok":true"#));
    assert!(response.body.contains(r#""apiVersion":"coven.daemon.v1""#));
    assert!(response.body.contains(r#""pid":12345"#));
    assert!(response.body.contains(r#""sessions":true"#));
    assert!(response.body.contains(r#""travel":true"#));
    assert!(response.body.contains(r#""scheduler":true"#));
    assert!(response.body.contains(r#""hub":true"#));
    assert!(response.body.contains(r#""executorDispatch":true"#));
    assert!(response.body.contains(r#""structuredErrors":true"#));
    assert!(response.body.contains(r#""storage":{"status""#));
    assert!(response.body.contains(r#""writerBacklogEvents":0"#));
    assert!(response.body.contains(r#""freeDiskBytes""#));
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert!(
        body.get("hub").is_none(),
        "health must omit hub state when no initialized store exists"
    );
    Ok(())
}

#[test]
fn health_does_not_create_store_files_in_writable_empty_home() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let writable_probe = temp_dir.path().join("writable-probe");
    std::fs::write(&writable_probe, "probe")?;
    std::fs::remove_file(writable_probe)?;

    let response = handle_request("GET", "/health", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    for file_name in ["coven.sqlite3", "coven.sqlite3-wal", "coven.sqlite3-shm"] {
        assert!(
            !temp_dir.path().join(file_name).exists(),
            "{file_name} must not be created by health"
        );
    }
    Ok(())
}

#[test]
fn hub_status_does_not_create_store_files_in_writable_empty_home() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let writable_probe = temp_dir.path().join("writable-probe");
    std::fs::write(&writable_probe, "probe")?;
    std::fs::remove_file(writable_probe)?;

    let response = handle_request("GET", "/api/v1/hub/status", temp_dir.path(), None)?;

    assert_eq!(response.status, 503);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "hub_unavailable");
    for file_name in ["coven.sqlite3", "coven.sqlite3-wal", "coven.sqlite3-shm"] {
        assert!(
            !temp_dir.path().join(file_name).exists(),
            "{file_name} must not be created by hub status"
        );
    }
    Ok(())
}

#[test]
fn health_and_hub_status_do_not_touch_initialized_store_files() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let store_path = temp_dir.path().join("coven.sqlite3");
    crate::store::initialize_store(&store_path)?;
    let conn = crate::store::open_initialized_store(&store_path)?;
    crate::hub::initialize_hub_identity(&conn)?;
    crate::hub::refresh_status_snapshot_from_connection(temp_dir.path(), &conn)?;
    crate::store::refresh_storage_health_snapshot_from_connection(temp_dir.path(), &conn, None)?;
    drop(conn);

    let before = sqlite_file_contents(temp_dir.path())?;
    let health = handle_request("GET", "/health", temp_dir.path(), None)?;
    let status = handle_request("GET", "/api/v1/hub/status", temp_dir.path(), None)?;
    let after = sqlite_file_contents(temp_dir.path())?;

    assert_eq!(health.status, 200);
    assert_eq!(status.status, 200);
    assert_eq!(after, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn health_and_hub_status_work_without_store_directory_write_access() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    let store_path = temp_dir.path().join("coven.sqlite3");
    crate::store::initialize_store(&store_path)?;
    let conn = crate::store::open_initialized_store(&store_path)?;
    crate::hub::initialize_hub_identity(&conn)?;
    crate::hub::refresh_status_snapshot_from_connection(temp_dir.path(), &conn)?;
    crate::store::refresh_storage_health_snapshot_from_connection(temp_dir.path(), &conn, None)?;
    drop(conn);

    let before = sqlite_file_contents(temp_dir.path())?;
    let original_permissions = std::fs::metadata(temp_dir.path())?.permissions();
    std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o500))?;
    let result = (|| -> anyhow::Result<()> {
        let health = handle_request("GET", "/health", temp_dir.path(), None)?;
        let status = handle_request("GET", "/api/v1/hub/status", temp_dir.path(), None)?;
        assert_eq!(health.status, 200);
        assert_eq!(status.status, 200);
        assert_eq!(sqlite_file_contents(temp_dir.path())?, before);
        Ok(())
    })();
    std::fs::set_permissions(temp_dir.path(), original_permissions)?;
    result
}

#[test]
fn health_uses_one_live_writer_snapshot_for_both_surfaces() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request_with_runtime(
        "GET",
        "/health",
        temp_dir.path(),
        None,
        None,
        &HealthRuntime,
    )?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;

    assert_eq!(body["capabilities"]["sessionHandoff"], true);
    assert_eq!(body["capabilities"]["sessionLaunchPolicy"], true);
    assert_eq!(body["eventWriter"]["queuedEvents"], 3);
    assert_eq!(body["eventWriter"]["queuedBytes"], 4096);
    assert_eq!(body["storage"]["writerBacklogEvents"], 3);
    assert_eq!(body["storage"]["writerBacklogBytes"], 4096);
    Ok(())
}

#[test]
fn health_degrades_when_storage_collection_cannot_start() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let parent_file = temp_dir.path().join("not-a-dir");
    std::fs::write(&parent_file, "marker")?;
    let missing_home = parent_file.join("missing-home");
    let response =
        handle_request_with_runtime("GET", "/health", &missing_home, None, None, &HealthRuntime)?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;

    assert_eq!(response.status, 200);
    assert_eq!(body["storage"]["status"], "degraded");
    assert!(
        body["storage"]["freeDiskBytes"].is_u64(),
        "free-space sampling may be known for the enclosing drive or unknown as zero"
    );
    assert_eq!(body["storage"]["maintenanceBlocked"], false);
    assert_eq!(body["storage"]["writerBacklogEvents"], 3);
    assert_eq!(body["storage"]["writerBacklogBytes"], 4096);
    assert!(body.get("eventWriter").is_some());
    assert!(body["eventWriter"].is_object());
    assert!(parent_file.is_file());
    assert!(!missing_home.exists());
    assert!(!missing_home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn routes_versioned_health_request_to_named_api_contract() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/health", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""apiVersion":"coven.daemon.v1""#));
    assert!(response.body.contains(r#""covenVersion""#));
    assert!(response.body.contains(r#""capabilities""#));
    assert!(response.body.contains(r#""eventCursor":"sequence""#));
    assert!(response.body.contains(r#""ok":true"#));
    Ok(())
}

#[test]
fn legacy_api_version_route_remains_a_route_token_diagnostic() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/api/v1/api-version", temp_dir.path(), None)?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;

    assert_eq!(response.status, 200);
    assert_eq!(body["apiVersion"], COVEN_API_ROUTE_VERSION);
    assert_eq!(body["apiVersion"], "v1");
    assert_eq!(
        body["supportedApiVersions"],
        json!(SUPPORTED_API_ROUTE_VERSIONS)
    );
    assert_eq!(body["supportedApiVersions"], json!(["v1"]));
    Ok(())
}

#[test]
fn health_is_the_named_contract_handshake() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let response = handle_request("GET", "/api/v1/health", temp_dir.path(), None)?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;

    assert_eq!(response.status, 200);
    assert_eq!(body["apiVersion"], COVEN_API_NAMED_VERSION);
    assert_eq!(body["apiVersion"], "coven.daemon.v1");
    assert!(body.get("supportedApiVersions").is_none());
    assert_eq!(body["capabilities"]["sessions"], true);
    assert_eq!(body["capabilities"]["events"], true);
    assert_eq!(body["capabilities"]["eventCursor"], "sequence");
    assert_eq!(body["capabilities"]["structuredErrors"], true);
    assert_eq!(body["capabilities"]["sessionHandoff"], true);
    assert_eq!(body["capabilities"]["sessionLaunchPolicy"], true);
    assert_eq!(
        body["capabilities"]["executionBindingContracts"],
        json!(["psyche.execution_binding.v1"])
    );
    Ok(())
}

#[test]
fn scheduler_decision_selects_available_executor_by_capability_and_queue_pressure(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let request = serde_json::json!({
        "jobId": "job-gpu-loop",
        "requiredCapabilities": ["gpu", "long-running-loop"],
        "taskWeight": "heavyweight",
        "travelState": "hub_active",
        "nodes": [
            {
                "nodeId": "node-stationary",
                "role": "stationary_executor",
                "available": true,
                "capabilities": ["shell"],
                "queuePressure": 0
            },
            {
                "nodeId": "node-compute-busy",
                "role": "compute_executor",
                "available": true,
                "capabilities": ["gpu", "long-running-loop"],
                "queuePressure": 8
            },
            {
                "nodeId": "node-compute-idle",
                "role": "compute_executor",
                "available": true,
                "capabilities": ["gpu", "long-running-loop"],
                "queuePressure": 1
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

    assert_eq!(response.status, 201);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert!(body["decisionId"].as_str().unwrap().starts_with("sched_"));
    assert_eq!(body["jobId"], "job-gpu-loop");
    assert_eq!(body["target"]["role"], "compute_executor");
    assert_eq!(body["target"]["nodeId"], "node-compute-idle");
    assert!(body["reason"]
        .as_str()
        .unwrap()
        .contains("required capability"));
    assert_eq!(
        body["inputs"]["requiredCapabilities"],
        serde_json::json!(["gpu", "long-running-loop"])
    );
    assert_eq!(body["inputs"]["queuePressure"], "low");
    assert_eq!(body["inputs"]["travelState"], "hub_active");

    let persisted = handle_request(
        "GET",
        &format!(
            "/api/v1/scheduler/decisions/{}",
            body["decisionId"].as_str().unwrap()
        ),
        temp_dir.path(),
        None,
    )?;
    assert_eq!(persisted.status, 200);
    assert_eq!(persisted.body, response.body);
    Ok(())
}

#[test]
fn scheduler_failure_simulation_redispatches_when_compute_executor_goes_offline_mid_loop(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let request = serde_json::json!({
        "loopId": "loop-gpu",
        "jobId": "job-gpu-loop",
        "currentNodeId": "compute-primary",
        "requiredCapabilities": ["gpu", "long-running-loop"],
        "loopResumable": true,
        "nodes": [
            {
                "nodeId": "compute-primary",
                "role": "compute_executor",
                "available": false,
                "capabilities": ["gpu", "long-running-loop"],
                "queuePressure": 3,
                "queuedJobIds": ["job-gpu-loop"]
            },
            {
                "nodeId": "compute-fallback",
                "role": "compute_executor",
                "available": true,
                "capabilities": ["gpu", "long-running-loop"],
                "queuePressure": 1,
                "queuedJobIds": []
            }
        ]
    });

    let response = handle_request_with_body(
        "POST",
        "/api/v1/scheduler/redispatch",
        temp_dir.path(),
        None,
        Some(&request.to_string()),
    )?;

    assert_eq!(response.status, 202);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["state"], "redispatched");
    assert_eq!(body["loopId"], "loop-gpu");
    assert_eq!(body["target"]["nodeId"], "compute-fallback");
    assert_eq!(body["preservedSubqueue"]["nodeId"], "compute-primary");
    assert_eq!(
        body["preservedSubqueue"]["jobIds"],
        serde_json::json!(["job-gpu-loop"])
    );
    assert!(body["reason"].as_str().unwrap().contains("offline"));
    assert!(body["decisionId"].as_str().unwrap().starts_with("sched_"));
    Ok(())
}

#[test]
fn scheduler_failure_simulation_pauses_when_stationary_executor_goes_offline_without_alternate(
) -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let request = serde_json::json!({
        "loopId": "loop-shell",
        "jobId": "job-shell-loop",
        "currentNodeId": "stationary-primary",
        "requiredCapabilities": ["shell"],
        "loopResumable": false,
        "nodes": [
            {
                "nodeId": "stationary-primary",
                "role": "stationary_executor",
                "available": false,
                "capabilities": ["shell"],
                "queuePressure": 2,
                "queuedJobIds": ["job-shell-loop"]
            }
        ]
    });

    let response = handle_request_with_body(
        "POST",
        "/api/v1/scheduler/redispatch",
        temp_dir.path(),
        None,
        Some(&request.to_string()),
    )?;

    assert_eq!(response.status, 202);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["state"], "paused");
    assert_eq!(body["loopId"], "loop-shell");
    assert_eq!(body["target"]["role"], "paused");
    assert_eq!(body["nodeAvailability"][0]["nodeId"], "stationary-primary");
    assert_eq!(body["nodeAvailability"][0]["available"], false);
    assert_eq!(body["preservedSubqueue"]["nodeId"], "stationary-primary");
    assert_eq!(
        body["preservedSubqueue"]["jobIds"],
        serde_json::json!(["job-shell-loop"])
    );
    Ok(())
}

#[test]
fn routes_store_vacuum_request_to_repair_response() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let conn = store::open_store(&store_path(home))?;
    store::insert_session(
        &conn,
        &store::SessionRecord {
            id: "session-1".into(),
            project_root: "/repo".into(),
            harness: "codex".into(),
            title: "demo".into(),
            status: "completed".into(),
            exit_code: Some(0),
            archived_at: Some("2026-01-01T00:00:00Z".into()),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            conversation_id: None,
            familiar_id: None,
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        },
    )?;
    store::insert_json_event(
        &conn,
        "session-1",
        "output",
        &json!({"text": "phoenix rises"}),
        "2026-01-01T00:00:01Z",
    )?;
    conn.execute(
        "INSERT INTO events_fts(events_fts) VALUES('delete-all')",
        [],
    )?;
    assert!(store::search_events(&conn, "phoenix")?.is_empty());
    drop(conn);

    let response = handle_request("POST", "/api/v1/store/vacuum", home, None)?;

    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["eventIndexRebuilt"], true);
    let conn = store::open_store(&store_path(home))?;
    assert_eq!(store::search_events(&conn, "phoenix")?.len(), 1);
    Ok(())
}

#[test]
fn rejects_unknown_api_version_prefixes() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v2/health", temp_dir.path(), None)?;

    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"invalid_request""#));
    Ok(())
}

#[test]
fn unsupported_version_rejection_pins_full_envelope() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v2/health", temp_dir.path(), None)?;
    let body: serde_json::Value = serde_json::from_str(&response.body)?;

    assert_eq!(response.status, 404);
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["message"], "Unsupported API version.");
    assert_eq!(body["error"]["details"]["apiVersion"], "v2");
    assert_eq!(
        body["error"]["details"]["supportedApiVersions"],
        json!(["v1"])
    );
    Ok(())
}

#[test]
fn rejects_malformed_api_route_prefixes() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    // The gate (and the router's fallback for non-API passthroughs) must
    // answer every unrouteable shape with the same 404 envelope: callers
    // cannot distinguish where the path was refused.
    for path in ["/api/v1/", "/api/v1", "/api/", "/api"] {
        let response = handle_request("GET", path, temp_dir.path(), None)?;
        let body: serde_json::Value = serde_json::from_str(&response.body)?;

        assert_eq!(response.status, 404, "path {path:?}");
        assert_eq!(body["error"]["code"], "not_found", "path {path:?}");
        assert_eq!(
            body["error"]["message"], "Route not found.",
            "path {path:?}"
        );
    }
    Ok(())
}

#[test]
fn routes_control_capabilities_discovery_to_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/capabilities", temp_dir.path(), None)?;
    let body: Value = serde_json::from_str(&response.body)?;
    let expected: Value = serde_json::from_str(include_str!(
        "../../../../../spec/coven-automations/v1/capabilities.json"
    ))?;
    let automations = body["capabilities"]
        .as_array()
        .and_then(|capabilities| {
            capabilities
                .iter()
                .find(|capability| capability["id"] == "coven.automations")
        })
        .expect("catalog includes coven.automations");

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""id":"coven.sessions""#));
    assert!(response.body.contains(r#""id":"coven.travel""#));
    assert!(response.body.contains(r#""id":"coven.scheduler""#));
    assert!(response.body.contains(r#""id":"coven.control.actions""#));
    assert!(response.body.contains(r#""id":"desktop.automation""#));
    assert!(response.body.contains(r#""policy":"requiresApproval""#));
    assert_eq!(automations["variantNegotiation"], expected);
    assert!(body.get("harness_capabilities").is_none());
    Ok(())
}

#[test]
fn control_action_routes_safe_capability_refresh() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let body = json!({
        "action": "coven.capabilities.refresh",
        "origin": "external-client",
        "intentId": "intent-1"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""accepted":true"#));
    assert!(response
        .body
        .contains(r#""action":"coven.capabilities.refresh""#));
    assert!(response.body.contains(r#""kind":"capabilities.refreshed""#));
    assert!(response.body.contains(r#""origin":"external-client""#));
    assert!(response.body.contains(r#""intentId":"intent-1""#));
    Ok(())
}

#[test]
fn control_actions_manage_routine_definitions_end_to_end() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let create_body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:daily-notes:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "daily-notes",
            "name": "Daily notes",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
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
    assert!(response.body.contains(r#""routine":"#));
    assert!(response.body.contains(r#""id":"daily-notes""#));
    assert!(response.body.contains(r#""outcome":"committed""#));

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&create_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""outcome":"replayed""#));
    assert!(response.body.contains(r#""firstCommittedAt":"#));
    let replay_body: Value = serde_json::from_str(&response.body)?;
    assert!(replay_body.get("event").is_none());

    let conflicting_create = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:daily-notes:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "daily-notes",
            "name": "Must not replace",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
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
        Some(&conflicting_create),
    )?;
    assert_eq!(response.status, 409);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response
        .body
        .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#));
    assert!(response
        .body
        .contains(r#""committedCommand":"definition.create.v1""#));
    assert!(response.body.contains(r#""committedRevision":1"#));

    let list_body = json!({ "action": "coven.automations.definition.list.v1" }).to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&list_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""routines":[{"#));
    assert!(response
        .body
        .contains(r#""revisionById":{"daily-notes":1}"#));

    let get_body = json!({
        "action": "coven.automations.definition.get.v1",
        "id": "daily-notes"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&get_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""name":"Daily notes""#));
    assert!(response.body.contains(r#""revision":1"#));

    let update_body = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:revise:daily-notes:0002",
        "expectedRevision": 1,
        "definition": {
            "schemaVersion": 1,
            "id": "daily-notes",
            "name": "Daily notes (renamed)",
            "status": "ACTIVE",
            "rrule": "FREQ=WEEKLY;BYDAY=MO,FR;BYHOUR=8,17",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 60,
            "runtime": "coven-code",
            "prompt": "Write the weekly reflection."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&update_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""name":"Daily notes (renamed)""#));
    assert!(response.body.contains(r#""status":"ACTIVE""#));

    let delete_body = json!({
        "action": "coven.automations.definition.tombstone.v1",
        "adoptionKey": "adopt:delete:daily-notes:0003",
        "expectedRevision": 2,
        "id": "daily-notes"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&delete_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""deleted":true"#));

    let get_tombstone_body = json!({
        "action": "coven.automations.definition.get.v1",
        "id": "daily-notes"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&get_tombstone_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""revision":3"#));
    assert!(response.body.contains(r#""tombstonedAt":"#));
    assert!(response.body.contains(r#""id":"daily-notes""#));

    let list_tombstones_body = json!({
        "action": "coven.automations.definition.list.v1",
        "includeTombstoned": true
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&list_tombstones_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response
        .body
        .contains(r#""revisionById":{"daily-notes":3}"#));
    assert!(response
        .body
        .contains(r#""tombstonedAtById":{"daily-notes":"#));

    Ok(())
}

#[test]
fn legacy_control_actions_remain_request_and_response_compatible() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let create = json!({
        "action": "coven.automations.create",
        "definition": {
            "schemaVersion": 1,
            "id": "legacy-compatible",
            "name": "Legacy",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Preserve the old request shape.",
            "legacyExtension": { "ignored": true }
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&create),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert!(body.get("event").is_some());
    assert!(body.get("result").is_none());
    assert!(body["event"]["payload"].get("createdAt").is_some());
    assert!(body["event"]["payload"].get("revision").is_none());
    assert!(body["event"]["payload"]["routine"]
        .get("legacyExtension")
        .is_none());

    let update = json!({
        "action": "coven.automations.update",
        "definition": {
            "schemaVersion": 1,
            "id": "legacy-compatible",
            "name": "Legacy revised",
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=10",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 60,
            "runtime": "coven-code",
            "prompt": "Preserve the old update shape."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&update),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        body["event"]["payload"]["routine"]["name"],
        "Legacy revised"
    );
    assert!(body["event"]["payload"].get("updatedAt").is_some());
    assert!(body["event"]["payload"].get("revision").is_none());

    let delete = json!({
        "action": "coven.automations.delete",
        "id": "legacy-compatible"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&delete),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        body["event"]["payload"],
        json!({ "id": "legacy-compatible", "deleted": true })
    );

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&delete),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        body["event"]["payload"],
        json!({ "id": "legacy-compatible", "deleted": false })
    );

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&create),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        body["event"]["payload"]["routine"]["id"],
        "legacy-compatible"
    );
    assert!(body["event"]["payload"].get("createdAt").is_some());

    let get = json!({
        "action": "coven.automations.get",
        "id": "legacy-compatible"
    })
    .to_string();
    let response =
        handle_request_with_body("POST", "/api/v1/actions", temp_dir.path(), None, Some(&get))?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""id":"legacy-compatible""#));
    Ok(())
}

#[test]
fn legacy_delete_cannot_erase_a_versioned_tombstone() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let create = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:retained-tombstone:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "retained-tombstone",
            "name": "Retained",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Retain the tombstone."
        }
    })
    .to_string();
    assert_eq!(
        handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&create),
        )?
        .status,
        200
    );

    let legacy_update = json!({
        "action": "coven.automations.update",
        "definition": {
            "schemaVersion": 1,
            "id": "retained-tombstone",
            "name": "Legacy overwrite",
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=10",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must not overwrite v1 authority."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&legacy_update),
    )?;
    assert_eq!(response.status, 400);
    assert!(response
        .body
        .contains("managed by the versioned authority API"));

    let legacy_delete = json!({
        "action": "coven.automations.delete",
        "id": "retained-tombstone"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&legacy_delete),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["event"]["payload"]["deleted"], false);

    let tombstone = json!({
        "action": "coven.automations.definition.tombstone.v1",
        "adoptionKey": "adopt:tombstone:retained-tombstone:0002",
        "expectedRevision": 1,
        "id": "retained-tombstone"
    })
    .to_string();
    assert_eq!(
        handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&tombstone),
        )?
        .status,
        200
    );

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&legacy_delete),
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["event"]["payload"]["deleted"], false);

    let get = json!({
        "action": "coven.automations.definition.get.v1",
        "id": "retained-tombstone"
    })
    .to_string();
    let response =
        handle_request_with_body("POST", "/api/v1/actions", temp_dir.path(), None, Some(&get))?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["event"]["payload"]["revision"], 2);
    assert!(body["event"]["payload"]["tombstonedAt"].is_string());
    Ok(())
}

#[test]
fn legacy_recreate_advances_revision_and_rejects_stale_v1_cas() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let legacy_definition = |name: &str| {
        json!({
            "action": "coven.automations.create",
            "definition": {
                "schemaVersion": 1,
                "id": "legacy-aba",
                "name": name,
                "status": "PAUSED",
                "rrule": "FREQ=DAILY;BYHOUR=9",
                "timezone": "local",
                "misfire": "latest",
                "overlap": "forbid",
                "timeoutMinutes": 30,
                "runtime": "coven-code",
                "prompt": "Preserve identity generations."
            }
        })
        .to_string()
    };
    assert_eq!(
        handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&legacy_definition("First generation")),
        )?
        .status,
        200
    );

    let delete = json!({
        "action": "coven.automations.delete",
        "id": "legacy-aba"
    })
    .to_string();
    assert_eq!(
        handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&delete),
        )?
        .status,
        200
    );
    assert_eq!(
        handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&legacy_definition("Second generation")),
        )?
        .status,
        200
    );

    let stale_revise = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:revise:legacy-aba:stale",
        "expectedRevision": 1,
        "definition": {
            "schemaVersion": 1,
            "id": "legacy-aba",
            "name": "Stale overwrite",
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=10",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must not overwrite the recreated identity."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&stale_revise),
    )?;
    assert_eq!(response.status, 409);
    assert!(response.body.contains(r#""code":"REVISION_CONFLICT""#));
    assert!(response.body.contains(r#""currentRevision":3"#));
    assert!(!response.body.contains("Stale overwrite"));
    Ok(())
}

#[test]
fn disabling_a_definition_stops_planning_without_rewriting_its_active_run() -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let first_due_tick = UtcTime::now() + jiff::SignedDuration::from_hours(2 * 24);
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let definition_status: String = conn.query_row(
        "SELECT status FROM automation_definitions WHERE id = 'cancellation-target'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        definition_status, "ACTIVE",
        "the fixture must start active so its planning assertion is non-vacuous"
    );
    let before_disable = crate::automations::occurrences::tick(&conn, first_due_tick)?;
    assert!(
        !before_disable.planned.is_empty(),
        "the active definition must plan a future occurrence before disable"
    );
    let planned_before_disable: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_occurrences
         WHERE automation_id = 'cancellation-target' AND kind = 'scheduled'",
        [],
        |row| row.get(0),
    )?;
    drop(conn);

    let disable_body = json!({
        "action": "coven.automations.definition.disable.v1",
        "adoptionKey": "adopt:disable:cancellation-target:0002",
        "expectedRevision": 1,
        "id": "cancellation-target",
        "reason": "operator disabled future runs"
    })
    .to_string();

    let disabled = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&disable_body),
    )?;
    assert_eq!(disabled.status, 200, "{}", disabled.body);

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let record = crate::automations::store::get_definition(&conn, "cancellation-target")?
        .context("disabled definition must remain readable")?;
    let mut revised_definition: Value = serde_json::from_str(&record.definition_json)?;
    revised_definition["status"] = json!("ACTIVE");
    drop(conn);
    let revise_body = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:revise:cancellation-target:disabled",
        "expectedRevision": 2,
        "definition": revised_definition
    })
    .to_string();
    let rejected_reactivation = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&revise_body),
    )?;
    assert_eq!(
        rejected_reactivation.status, 422,
        "{}",
        rejected_reactivation.body
    );

    let history = cancellation_history(temp_dir.path())?;
    let run = &history["event"]["payload"]["runs"][0];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["sessionId"], session_id);
    assert_eq!(run["status"], "running");
    assert_eq!(run["attempts"][0]["id"], attempt_id);
    assert_eq!(run["attempts"][0]["state"], "started");

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let definition_status: String = conn.query_row(
        "SELECT status FROM automation_definitions WHERE id = 'cancellation-target'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(definition_status, "DISABLED");
    let report = crate::automations::occurrences::tick(
        &conn,
        first_due_tick + jiff::SignedDuration::from_hours(2 * 24),
    )?;
    assert!(
        report.planned.is_empty() && report.claimed.is_empty(),
        "a disabled definition must not plan or claim future work: {report:?}"
    );
    let planned_after_disable: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_occurrences
         WHERE automation_id = 'cancellation-target' AND kind = 'scheduled'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        planned_after_disable, planned_before_disable,
        "disable must prevent future planning without rewriting the existing run"
    );
    Ok(())
}

#[test]
fn disabled_definitions_cannot_bypass_explicit_lifecycle_commands() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let definition = |id: &str, status: &str| {
        json!({
            "schemaVersion": 1,
            "id": id,
            "name": "Lifecycle guard",
            "status": status,
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Preserve explicit lifecycle authority."
        })
    };
    let legacy_create = json!({
        "action": "coven.automations.create",
        "definition": definition("legacy-lifecycle-guard", "ACTIVE")
    })
    .to_string();
    let created = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&legacy_create),
    )?;
    assert_eq!(created.status, 200, "{}", created.body);

    let disable = json!({
        "action": "coven.automations.definition.disable.v1",
        "adoptionKey": "adopt:disable:legacy-lifecycle-guard:0001",
        "expectedRevision": 1,
        "id": "legacy-lifecycle-guard"
    })
    .to_string();
    let disabled = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&disable),
    )?;
    assert_eq!(disabled.status, 200, "{}", disabled.body);
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    conn.execute(
        "UPDATE automation_definitions
         SET lifecycle_state = 'draft'
         WHERE id = 'legacy-lifecycle-guard' AND status = 'DISABLED'",
        [],
    )?;
    drop(conn);

    let legacy_reactivation = json!({
        "action": "coven.automations.update",
        "definition": definition("legacy-lifecycle-guard", "ACTIVE")
    })
    .to_string();
    let rejected = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&legacy_reactivation),
    )?;
    assert_eq!(rejected.status, 400, "{}", rejected.body);

    for (action, adoption_key, id, expected_status) in [
        (
            "coven.automations.create",
            None,
            "legacy-created-disabled",
            400,
        ),
        (
            "coven.automations.definition.create.v1",
            Some("adopt:create:disabled-lifecycle-guard:0001"),
            "v1-created-disabled",
            422,
        ),
    ] {
        let mut request = json!({
            "action": action,
            "definition": definition(id, "DISABLED")
        });
        if let Some(adoption_key) = adoption_key {
            request["adoptionKey"] = json!(adoption_key);
        }
        let rejected = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&request.to_string()),
        )?;
        assert_eq!(rejected.status, expected_status, "{}", rejected.body);
    }

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let status: String = conn.query_row(
        "SELECT status FROM automation_definitions
         WHERE id = 'legacy-lifecycle-guard'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(status, "DISABLED");
    Ok(())
}

#[test]
fn tombstoning_an_active_definition_stops_future_planning_without_rewriting_its_run(
) -> anyhow::Result<()> {
    let (temp_dir, run_id, attempt_id, session_id) = start_running_automation_for_cancellation()?;
    let first_due_tick = UtcTime::now() + jiff::SignedDuration::from_hours(2 * 24);
    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let before_tombstone = crate::automations::occurrences::tick(&conn, first_due_tick)?;
    assert!(
        !before_tombstone.planned.is_empty(),
        "the active definition must plan before its tombstone is applied"
    );
    let planned_before_tombstone: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_occurrences
         WHERE automation_id = 'cancellation-target' AND kind = 'scheduled'",
        [],
        |row| row.get(0),
    )?;
    drop(conn);

    let tombstone_body = json!({
        "action": "coven.automations.definition.tombstone.v1",
        "adoptionKey": "adopt:tombstone:cancellation-target:planning",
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

    let history = cancellation_history(temp_dir.path())?;
    let run = &history["event"]["payload"]["runs"][0];
    assert_eq!(run["id"], run_id);
    assert_eq!(run["sessionId"], session_id);
    assert_eq!(run["status"], "running");
    assert_eq!(run["attempts"][0]["id"], attempt_id);
    assert_eq!(run["attempts"][0]["state"], "started");

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let report = crate::automations::occurrences::tick(
        &conn,
        first_due_tick + jiff::SignedDuration::from_hours(2 * 24),
    )?;
    assert!(
        report.planned.is_empty() && report.claimed.is_empty(),
        "a tombstoned definition must not plan or claim future work: {report:?}"
    );
    let planned_after_tombstone: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_occurrences
         WHERE automation_id = 'cancellation-target' AND kind = 'scheduled'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        planned_after_tombstone, planned_before_tombstone,
        "tombstoning must retain in-flight history without creating future occurrences"
    );
    Ok(())
}

#[test]
fn control_action_rejects_stale_automation_revision_without_mutation() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let create_body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:revision-guard:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "revision-guard",
            "name": "Original",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Keep the original."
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

    let stale_update = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:revise:revision-guard:stale",
        "expectedRevision": 9,
        "definition": {
            "schemaVersion": 1,
            "id": "revision-guard",
            "name": "Must not land",
            "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=10",
            "timezone": "utc",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Do not persist."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&stale_update),
    )?;
    assert_eq!(response.status, 409);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response.body.contains(r#""code":"REVISION_CONFLICT""#));
    assert!(response.body.contains(r#""currentRevision":1"#));

    let get_body = json!({
        "action": "coven.automations.definition.get.v1",
        "id": "revision-guard"
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&get_body),
    )?;
    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""name":"Original""#));
    assert!(!response.body.contains("Must not land"));
    Ok(())
}

#[test]
fn control_actions_reject_invalid_routine_definitions() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:bad-schedule:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "bad schedule!",
            "name": "Bad",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Never runs."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&body),
    )?;
    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response
        .body
        .contains("coven.automations.definition.create.v1"));
    assert!(response.body.contains(r#""code":"VALIDATION_FAILED""#));
    assert!(!response.body.contains(r#""accepted":true"#));
    Ok(())
}

#[test]
fn control_actions_preserve_validation_precedence_over_capability_refusal() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let complete_definition = json!({
        "schemaVersion": 1,
        "id": "validation-precedence",
        "name": "Validation precedence",
        "status": "PAUSED",
        "rrule": "FREQ=DAILY;BYHOUR=9",
        "timezone": "local",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Must not be stored."
    });
    let cases = [
        ("partial", json!({"misfire": "backfill"})),
        ("malformed-retry", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["retry"] = json!({
                "maxAttempts": 3,
                "backoffPolicy": ["linear"]
            });
            definition
        }),
        ("unknown-field", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["futureField"] = json!("must fail closed");
            definition
        }),
        ("malformed-rich-policy", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "retry": {
                    "maxAttempts": 2,
                    "backoffPolicy": "none",
                    "retryableClasses": [1]
                }
            });
            definition
        }),
        ("malformed-rich-schedule", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["trigger"] = json!({
                "variant": "schedule",
                "version": 1,
                "schedule": {
                    "rrule": "FREQ=YEARLY;BYHOUR=not-a-number",
                    "timezone": "utc"
                }
            });
            definition
        }),
        ("missing-rich-schedule-version", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["trigger"] = json!({
                "variant": "schedule",
                "schedule": {
                    "rrule": "FREQ=DAILY",
                    "timezone": "utc"
                }
            });
            definition
        }),
        ("fixed-rich-retry-missing-seconds", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "retry": {
                    "maxAttempts": 2,
                    "backoffPolicy": "fixed"
                }
            });
            definition
        }),
        ("noncanonical-flat-policy", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["misfire"] = json!(" backfill ");
            definition
        }),
        ("noncanonical-rich-union-discriminator", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["trigger"] = json!({
                "variant": " webhook ",
                "version": 1,
                "webhook": {}
            });
            definition
        }),
        ("unsupported-rich-delivery-mode", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "delivery": {
                    "outputTarget": "nested-result.md",
                    "mode": "stream"
                }
            });
            definition
        }),
        ("bad-rich-delivery-target", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "delivery": {
                    "outputTarget": 7,
                    "mode": "atomic"
                }
            });
            definition
        }),
        ("rich-delivery-target-missing-mode", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "delivery": {
                    "outputTarget": "nested-result.md"
                }
            });
            definition
        }),
        ("noncanonical-rich-delivery-mode", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "delivery": {
                    "outputTarget": "nested-result.md",
                    "mode": " atomic "
                }
            });
            definition
        }),
        ("unsupported-rich-misfire", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "misfire": {"disposition": "backfill"}
            });
            definition
        }),
        ("unsupported-rich-concurrency", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "concurrency": {"overlap": "parallel"}
            });
            definition
        }),
        ("supported-rich-action-missing-version", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["action"] = json!({
                "variant": "familiarInvocation",
                "prompt": "Run it."
            });
            definition
        }),
        ("unsupported-rich-condition-missing-version", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["conditions"] = json!([{
                "variant": "branch",
                "branch": {"expression": "result.ok"}
            }]);
            definition
        }),
        ("malformed-rrule", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["rrule"] = json!("FREQ=DAILY;BYHOUR=not-a-number");
            definition
        }),
        ("malformed-retention", {
            let mut definition = complete_definition.clone();
            definition["outputTarget"] = json!("result.md");
            definition["policies"] = json!({
                "retention": {
                    "occurrenceHistory": {"classification": false}
                }
            });
            definition
        }),
    ];

    for (case, definition) in cases {
        let body = json!({
            "action": "coven.automations.definition.create.v1",
            "adoptionKey": format!("adopt:create:validation-precedence:{case}"),
            "definition": definition
        })
        .to_string();
        let response = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&body),
        )?;

        assert_eq!(response.status, 400, "{case}: {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "VALIDATION_FAILED", "{case}");
    }

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let definition_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM automation_definitions", [], |row| {
            row.get(0)
        })?;
    assert_eq!(definition_count, 0);
    Ok(())
}

#[test]
fn v1_definition_validation_replay_scrubs_legacy_secret_bearing_storage() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    for command_kind in ["create", "revise"] {
        let id = format!("legacy-secret-api-{command_kind}");
        let definition = json!({
            "schemaVersion": 1,
            "id": id,
            "name": "Legacy validation replay",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "invalid legacy timezone",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must not run."
        });
        let action = format!("coven.automations.definition.{command_kind}.v1");
        let source_key = format!("adopt:{command_kind}:legacy-secret-source:0001");
        let replay_key = format!("adopt:{command_kind}:legacy-secret-replay:0001");
        let mismatch_key = format!("adopt:{command_kind}:legacy-secret-mismatch:0001");
        let request_for = |adoption_key: &str, definition: Value| {
            let mut request = json!({
                "action": action,
                "adoptionKey": adoption_key,
                "definition": definition
            });
            if command_kind == "revise" {
                request["expectedRevision"] = json!(7);
            }
            request
        };
        let source_request = request_for(&source_key, definition.clone()).to_string();
        let source = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&source_request),
        )?;
        assert_eq!(source.status, 400, "{command_kind}: {}", source.body);

        let conn = store::open_store(&store_path(temp_dir.path()))?;
        let request_digest: String = conn.query_row(
            "SELECT request_digest
             FROM automation_command_adoptions
             WHERE adoption_key = ?1",
            [&source_key],
            |row| row.get(0),
        )?;
        let secret = format!("SECRET_{command_kind}_API_VALIDATION_VALUE");
        let legacy_response = json!({
            "outcome": "rejected",
            "error": {
                "code": "VALIDATION_FAILED",
                "httpStatus": 400,
                "message": format!("legacy validation exposed {secret}"),
                "retryable": true,
                "details": {"submittedValue": secret},
                "adoption": {
                    "key": replay_key,
                    "conflictOutcome": "rejected"
                },
                "currentRevision": 4
            }
        })
        .to_string();
        for adoption_key in [&replay_key, &mismatch_key] {
            conn.execute(
                "INSERT INTO automation_command_adoptions (
                    adoption_key, request_digest, command, automation_id, outcome,
                    revision, response_json, adopted_at
                 ) VALUES (?1, ?2, ?3, ?4, 'rejected', 4, ?5, ?6)",
                rusqlite::params![
                    adoption_key,
                    request_digest,
                    format!("definition.{command_kind}.v1"),
                    id,
                    legacy_response,
                    "2026-09-03T09:00:00.000Z",
                ],
            )?;
        }
        drop(conn);

        let exact_request = request_for(&replay_key, definition.clone()).to_string();
        let replay = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&exact_request),
        )?;
        assert_eq!(replay.status, 400, "{command_kind}: {}", replay.body);
        let replay_body: Value = serde_json::from_str(&replay.body)?;
        assert_eq!(replay_body["error"]["code"], "VALIDATION_FAILED");
        assert_eq!(
            replay_body["error"]["message"],
            "automation definition failed validation"
        );
        assert_eq!(replay_body["error"]["retryable"], false);
        assert_eq!(replay_body["error"]["currentRevision"], 4);
        assert!(replay_body["error"].get("details").is_none());
        assert!(replay_body["error"].get("adoption").is_none());
        assert!(!replay.body.contains(&secret));

        let conn = store::open_store(&store_path(temp_dir.path()))?;
        let sanitized_response: String = conn.query_row(
            "SELECT response_json
             FROM automation_command_adoptions
             WHERE adoption_key = ?1",
            [&replay_key],
            |row| row.get(0),
        )?;
        assert!(!sanitized_response.contains(&secret));
        drop(conn);

        let repeated = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&exact_request),
        )?;
        assert_eq!(repeated.body, replay.body);
        let conn = store::open_store(&store_path(temp_dir.path()))?;
        let repeated_response: String = conn.query_row(
            "SELECT response_json
             FROM automation_command_adoptions
             WHERE adoption_key = ?1",
            [&replay_key],
            |row| row.get(0),
        )?;
        assert_eq!(repeated_response, sanitized_response);
        drop(conn);

        let mut changed_definition = definition;
        changed_definition["prompt"] = json!("Changed request.");
        let mismatch_request = request_for(&mismatch_key, changed_definition).to_string();
        let mismatch = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&mismatch_request),
        )?;
        assert_eq!(mismatch.status, 409, "{command_kind}: {}", mismatch.body);
        assert!(mismatch
            .body
            .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#));
        let conn = store::open_store(&store_path(temp_dir.path()))?;
        let unchanged_response: String = conn.query_row(
            "SELECT response_json
             FROM automation_command_adoptions
             WHERE adoption_key = ?1",
            [&mismatch_key],
            |row| row.get(0),
        )?;
        assert_eq!(unchanged_response, legacy_response);
        assert!(unchanged_response.contains(&secret));
    }

    Ok(())
}

#[test]
fn control_actions_refuse_unsupported_rich_policy_variants() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    for (case, policies, expected_variant) in [
        (
            "retry-class",
            json!({
                "retry": {
                    "maxAttempts": 2,
                    "backoffPolicy": "none",
                    "retryableClasses": ["runtime_unavailable", "ambiguous"]
                }
            }),
            "retry.safe-classes.ambiguous",
        ),
        (
            "retention",
            json!({
                "retention": {
                    "occurrenceHistory": {"classification": "standard"},
                    "runLogs": {"classification": "ephemeral"}
                }
            }),
            "retention.ephemeral",
        ),
    ] {
        let body = json!({
            "action": "coven.automations.definition.create.v1",
            "adoptionKey": format!("adopt:create:unsupported-policy:{case}"),
            "definition": {
                "schemaVersion": 1,
                "id": format!("unsupported-policy-{case}"),
                "name": "Unsupported policy",
                "status": "PAUSED",
                "rrule": "FREQ=DAILY;BYHOUR=9",
                "timezone": "local",
                "misfire": "latest",
                "overlap": "forbid",
                "timeoutMinutes": 30,
                "runtime": "coven-code",
                "prompt": "Must not be stored.",
                "policies": policies
            }
        })
        .to_string();
        let response = handle_request_with_body(
            "POST",
            "/api/v1/actions",
            temp_dir.path(),
            None,
            Some(&body),
        )?;

        assert_eq!(response.status, 422, "{case}: {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "CAPABILITY_UNSUPPORTED", "{case}");
        assert_eq!(
            body["error"]["details"]["variant"], expected_variant,
            "{case}"
        );
    }

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let definition_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM automation_definitions", [], |row| {
            row.get(0)
        })?;
    assert_eq!(definition_count, 0);
    Ok(())
}

#[test]
fn control_actions_durably_reject_unsupported_create_and_revise_variants() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let unsupported_create = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:unsupported-http:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "unsupported-create-http",
            "name": "Unsupported create",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "outputTarget": "result.md",
            "prompt": "Must not be stored."
        }
    });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&unsupported_create.to_string()),
    )?;
    assert_eq!(response.status, 422);
    let first_create: Value = serde_json::from_str(&response.body)?;
    assert_eq!(first_create["ok"], false);
    assert_eq!(first_create["accepted"], false);
    assert_eq!(first_create["status"], "rejected");
    assert_eq!(first_create["error"]["code"], "CAPABILITY_UNSUPPORTED");
    assert_eq!(
        first_create["error"]["message"],
        "automation definition uses a variant not supported by the negotiated contract profile"
    );
    assert_eq!(
        first_create["error"]["details"]["variant"],
        "outputTarget.atomic"
    );
    assert_eq!(
        first_create["error"]["details"]["contractProfile"],
        "coven.automations.v1"
    );
    assert!(first_create.get("event").is_none());

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&unsupported_create.to_string()),
    )?;
    assert_eq!(response.status, 422);
    assert_eq!(serde_json::from_str::<Value>(&response.body)?, first_create);

    let mut changed_create = unsupported_create.clone();
    changed_create["definition"]["outputTarget"] = json!("different.md");
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&changed_create.to_string()),
    )?;
    assert_eq!(response.status, 409);
    assert!(response
        .body
        .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#));

    let valid_create = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:revise-http:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "revise-http",
            "name": "Original",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Original prompt."
        }
    });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&valid_create.to_string()),
    )?;
    assert_eq!(response.status, 200);

    let unsupported_revise = json!({
        "action": "coven.automations.definition.revise.v1",
        "adoptionKey": "adopt:revise:unsupported-http:0002",
        "expectedRevision": 1,
        "definition": {
            "schemaVersion": 1,
            "id": "revise-http",
            "name": "Must not land",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Must not be stored.",
            "action": {
                "variant": "pipeline",
                "version": 1,
                "steps": [{"prompt": "First step"}]
            }
        }
    });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&unsupported_revise.to_string()),
    )?;
    assert_eq!(response.status, 422);
    let first_revise: Value = serde_json::from_str(&response.body)?;
    assert_eq!(first_revise["ok"], false);
    assert_eq!(first_revise["accepted"], false);
    assert_eq!(first_revise["status"], "rejected");
    assert_eq!(first_revise["error"]["code"], "CAPABILITY_UNSUPPORTED");
    assert_eq!(
        first_revise["error"]["details"]["variant"],
        "action.pipeline"
    );
    assert_eq!(
        first_revise["error"]["details"]["contractProfile"],
        "coven.automations.v1"
    );
    assert!(first_revise.get("event").is_none());

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&unsupported_revise.to_string()),
    )?;
    assert_eq!(response.status, 422);
    assert_eq!(serde_json::from_str::<Value>(&response.body)?, first_revise);

    let mut changed_revise = unsupported_revise;
    changed_revise["definition"]["action"]["variant"] = json!("batch");
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&changed_revise.to_string()),
    )?;
    assert_eq!(response.status, 409);
    assert!(response
        .body
        .contains(r#""code":"ADOPTION_REPLAY_MISMATCH""#));

    let conn = store::open_store(&store_path(temp_dir.path()))?;
    let definition = crate::automations::store::get_definition(&conn, "revise-http")?
        .expect("original definition remains");
    assert_eq!(definition.revision, 1);
    assert!(definition.definition_json.contains(r#""name":"Original""#));
    assert!(crate::automations::store::get_definition(&conn, "unsupported-create-http")?.is_none());
    let definition_events: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_events
         WHERE stream_kind = 'automation'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(definition_events, 1);
    let rejected_adoptions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM automation_command_adoptions
         WHERE outcome = 'rejected'
           AND adoption_key IN (
               'adopt:create:unsupported-http:0001',
               'adopt:revise:unsupported-http:0002'
           )",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(rejected_adoptions, 2);
    Ok(())
}

#[test]
fn control_actions_durably_reject_unsafe_integer_definitions() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let body = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:unsafe-integer:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "unsafe-integer",
            "name": "Unsafe integer",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 9_007_199_254_740_992_u64,
            "runtime": "coven-code",
            "prompt": "Never runs."
        }
    })
    .to_string();
    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&body),
    )?;
    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response.body.contains(r#""code":"VALIDATION_FAILED""#));

    let corrected = json!({
        "action": "coven.automations.definition.create.v1",
        "adoptionKey": "adopt:create:unsafe-integer:0001",
        "definition": {
            "schemaVersion": 1,
            "id": "unsafe-integer",
            "name": "Corrected",
            "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9",
            "timezone": "local",
            "misfire": "latest",
            "overlap": "forbid",
            "timeoutMinutes": 30,
            "runtime": "coven-code",
            "prompt": "Still must use a new key."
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
    Ok(())
}

#[test]
fn control_actions_reject_automation_domain_failures() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let body = json!({
        "action": "coven.automations.run",
        "id": "missing"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response.body.contains("no routine with id"));
    assert!(!response.body.contains(r#""event":"#));
    Ok(())
}

#[test]
fn capabilities_only_advertise_routable_control_actions() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/capabilities", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    assert!(response
        .body
        .contains(r#""actions":["coven.capabilities.refresh"]"#));
    assert!(!response.body.contains("coven.sessions.launch"));
    assert!(!response.body.contains("desktop.window.focus"));
    Ok(())
}

#[test]
fn routes_harness_capability_aggregate_to_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request(
        "GET",
        "/api/v1/capabilities/harnesses",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""harness_capabilities""#));
    assert!(response.body.contains(r#""coven_skills""#));
    assert!(response.body.contains(r#""scanned_at""#));
    for harness in ["codex", "claude", "copilot"] {
        assert!(
            response
                .body
                .contains(&format!(r#""harness_id":"{harness}""#)),
            "aggregate missing manifest for `{harness}`: {}",
            response.body
        );
    }
    // The bare path stays the control-plane catalog: no harness manifests.
    let catalog = handle_request("GET", "/api/v1/capabilities", temp_dir.path(), None)?;
    assert!(!catalog.body.contains(r#""harness_capabilities""#));
    Ok(())
}

#[test]
fn harness_capability_aggregate_accepts_refresh_query() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request(
        "GET",
        "/api/v1/capabilities/harnesses?refresh=1",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""harness_capabilities""#));
    Ok(())
}

#[test]
fn routes_single_harness_capability_manifest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/capabilities/codex", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    assert!(response.body.contains(r#""harness_id":"codex""#));
    assert!(response.body.contains(r#""global_instructions""#));
    Ok(())
}

#[test]
fn unknown_harness_capability_manifest_fails_closed_with_structured_error() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/capabilities/warlock", temp_dir.path(), None)?;

    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"harness_not_found""#));
    assert!(response.body.contains(r#""harnessId":"warlock""#));
    Ok(())
}

#[test]
fn malformed_control_actions_fail_closed_with_structured_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let malformed = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some("{not-json"),
    )?;
    let missing = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(r#"{"origin":"external-client"}"#),
    )?;
    let empty = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(r#"{"action":"   "}"#),
    )?;
    let non_object = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(r#"["not","an","object"]"#),
    )?;

    assert_eq!(malformed.status, 400);
    assert_eq!(missing.status, 400);
    assert_eq!(empty.status, 400);
    assert_eq!(non_object.status, 400);
    assert!(malformed.body.contains(r#""accepted":false"#));
    assert!(malformed.body.contains(r#""action":"(unknown)""#));
    assert!(missing.body.contains("request body requires string field"));
    assert!(empty.body.contains("request body requires string field"));
    assert!(non_object
        .body
        .contains("request body must be a JSON object"));
    Ok(())
}

#[test]
fn control_action_blocks_unknown_actions_before_adapters_run() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let body = json!({
        "action": "desktop.deleteEverything",
        "origin": "external-client"
    })
    .to_string();

    let response = handle_request_with_body(
        "POST",
        "/api/v1/actions",
        temp_dir.path(),
        None,
        Some(&body),
    )?;

    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""accepted":false"#));
    assert!(response.body.contains("unknown action"));
    Ok(())
}

#[test]
fn root_binding_with_only_parent_present_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["parent"] = json!({
        "sessionId": "parent-1",
        "graphId": "graph-1",
        "nodeId": "node-1",
        "attemptId": "attempt-1"
    });

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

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
fn root_binding_with_only_delegation_digest_present_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let mut binding = root_binding("sage");
    binding["delegationDigest"] = json!(digest('e'));

    let (response, runtime) = run_bound_launch(&temp_dir, &project_root, "sage", binding)?;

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
fn conversation_id_rejects_shell_metacharacters() {
    // Ids carrying whitespace or shell metacharacters must be rejected so they
    // can never reach the harness CLI's `--session-id`/`--resume`/`resume` argv,
    // where on Windows a `.cmd` shim would re-parse cmd.exe metacharacters.
    for bad in [
        "not-a-uuid & calc.exe",
        "a|b",
        "a b",
        "$(whoami)",
        "a\"b",
        "a^b",
    ] {
        let payload = json!({"conversation": {"mode": "resume", "id": bad}});
        assert!(
            conversation_from_payload(&payload).is_err(),
            "expected {bad:?} to be rejected"
        );
    }
    // UUIDs and opaque slugs are accepted.
    for good in [
        "11111111-2222-3333-4444-555555555555",
        "abc-123",
        "sess_1.2",
    ] {
        let payload = json!({"conversation": {"mode": "init", "id": good}});
        assert!(
            conversation_from_payload(&payload)
                .expect("shell-safe id should parse")
                .is_some(),
            "expected {good:?} to be accepted"
        );
    }
}

#[test]
fn delegation_settles_a_call_while_the_independent_writer_is_busy() -> anyhow::Result<()> {
    let home = tempfile::tempdir()?;
    seed_familiars_toml(home.path())?;
    let root = home.path().join("repo");
    std::fs::create_dir(&root)?;
    let body = json!({"projectRoot":root,"harness":"codex","prompt":"hello",
        "callerFamiliarId":"cody","familiarId":"sage"})
    .to_string();
    let writer = store::registration::RegistrationWriter::default();
    let response = writer.with_connection(&store_path(home.path()), |conn| {
        launch_session_with_executor(
            home.path(),
            Some(&body),
            RequestAuthority::OwnerLocalIpc,
            Some(&writer),
            &mut |launch, _| {
                store::update_session_status(
                    conn,
                    &launch.id,
                    "completed",
                    Some(0),
                    &current_timestamp(),
                )?;
                Ok(())
            },
        )
    })?;
    assert_eq!(response.status, 201, "{}", response.body);
    let row: store::SessionRecord = serde_json::from_str(&response.body)?;
    let calls = crate::coven_calls::load_calls(home.path())?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].session_id.as_deref(), Some(row.id.as_str()));
    assert_eq!(calls[0].status, "completed");
    Ok(())
}

#[test]
fn runtime_not_live_errors_become_conflict_responses() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    insert_test_session(temp_dir.path(), "session-1")?;
    let runtime = NotLiveRuntime;

    let input = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/input",
        temp_dir.path(),
        None,
        Some(r#"{"data":"hello"}"#),
        &runtime,
    )?;
    let kill = handle_request_with_runtime(
        "POST",
        "/sessions/session-1/kill",
        temp_dir.path(),
        None,
        None,
        &runtime,
    )?;

    assert_eq!(input.status, 409);
    assert_eq!(kill.status, 409);
    assert!(input.body.contains(r#""code":"session_not_live""#));
    assert!(kill.body.contains(r#""code":"session_not_live""#));
    Ok(())
}

#[test]
fn writer_backed_untargeted_cast_bypasses_writer_capacity_and_persists_to_cockpit() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let runtime = WriterBackedRuntime::new(crate::event_writer::EventWriter::start(
        temp_dir.path().to_path_buf(),
    )?);
    let code = "x".repeat(3 * 1024 * 1024);
    let body = serde_json::to_string(&json!({ "code": code }))?;
    assert!(body.len() < crate::daemon::MAX_SOCKET_BODY_BYTES);

    let response = handle_request_with_runtime(
        "POST",
        "/cast",
        temp_dir.path(),
        None,
        Some(&body),
        &runtime,
    )?;

    assert_eq!(response.status, 202);
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    let events = crate::store::list_events(&conn, "__cockpit__")?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "cast");
    let payload: Value = serde_json::from_str(&events[0].payload_json)?;
    assert_eq!(payload["code"].as_str(), Some(code.as_str()));
    let health = runtime.writer.health();
    assert_eq!(health.queued_events, 0);
    assert_eq!(health.committed_events, 0);
    Ok(())
}

#[test]
fn post_cast_rejects_missing_code() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({ "target": "sess-1" });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/cast",
        temp.path(),
        None,
        Some(&body.to_string()),
    )?;
    assert_eq!(response.status, 400);
    Ok(())
}

#[test]
fn post_cast_with_unknown_target_returns_404() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let body = json!({ "code": "/status", "target": "no-such-session" });
    let response = handle_request_with_body(
        "POST",
        "/api/v1/cast",
        temp.path(),
        None,
        Some(&body.to_string()),
    )?;
    assert_eq!(response.status, 404);
    assert!(
        response.body.contains(r#""code":"session_not_found""#),
        "expected session_not_found body; got: {}",
        response.body
    );
    assert!(
        response.body.contains(r#""sessionId":"no-such-session""#),
        "expected sessionId in error details; got: {}",
        response.body
    );
    Ok(())
}

#[test]
fn empty_array_stubs_return_200_with_empty_json_array() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    for route in [
        "/api/v1/familiars",
        "/api/v1/skills",
        "/api/v1/memory",
        "/api/v1/research",
    ] {
        let response = handle_request("GET", route, home, None)?;
        assert_eq!(response.status, 200, "route {route}");
        assert_eq!(response.content_type, "application/json", "route {route}");
        assert_eq!(response.body, "[]", "route {route}");
    }
    Ok(())
}

#[test]
fn get_cast_codes_returns_grammar_templates() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let response = handle_request("GET", "/api/v1/cast-codes", temp.path(), None)?;
    assert_eq!(response.status, 200);
    assert_eq!(response.content_type, "application/json");
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    let codes = body.as_array().expect("cast-codes returns an array");
    let literals: Vec<&str> = codes
        .iter()
        .map(|c| c["code"].as_str().expect("code is a string"))
        .collect();
    assert!(literals.contains(&"~?"));
    assert!(literals.contains(&"~>{familiar}"));
    assert!(literals.contains(&"~delegate:{familiar}"));
    assert!(literals.contains(&"~broadcast *"));
    // No per-familiar literals — those are cockpit-side concerns once the
    // daemon learns about specific familiars.
    for code in &literals {
        assert!(
            !code.contains("sage") && !code.contains("cody"),
            "unexpected per-familiar literal in /cast-codes: {code}"
        );
    }
    let first = &codes[0];
    assert_eq!(first["type"], "status");
    Ok(())
}

#[test]
fn delete_eval_loop_run_lock_clears_with_force() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let eval_dir = home.join("familiars").join("sage").join("eval-loop");
    std::fs::create_dir_all(&eval_dir)?;
    std::fs::write(eval_dir.join("run.lock"), "run-123")?;

    let response = handle_request_with_body(
        "DELETE",
        "/api/v1/skills/eval-loop/sage/run-lock",
        home,
        None,
        Some(r#"{"force":true}"#),
    )?;

    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["cleared"], true);
    assert!(!eval_dir.join("run.lock").exists());
    Ok(())
}

#[test]
fn delete_eval_loop_run_lock_rejects_fresh_lock_without_force() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let eval_dir = home.join("familiars").join("sage").join("eval-loop");
    std::fs::create_dir_all(&eval_dir)?;
    std::fs::write(eval_dir.join("run.json"), r#"{"runId":"run-123"}"#)?;
    std::fs::write(eval_dir.join("run.lock"), "run-123")?;

    let response = handle_request_with_body(
        "DELETE",
        "/api/v1/skills/eval-loop/sage/run-lock",
        home,
        None,
        Some(r#"{"force":false}"#),
    )?;

    assert_eq!(response.status, 409);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "lock_not_stale");
    assert!(eval_dir.join("run.lock").exists());
    Ok(())
}

#[test]
fn scheduled_staging_quota_failure_releases_audit_reservation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;
    write_pending_quota_fillers(
        home,
        b"{}",
        crate::proposal_store::MAX_PENDING_PROPOSALS,
        "quota",
    )?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"must not publish\n"}]}"#,
    )?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "proposal_quota_exceeded");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let reservations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM coven_ward_audit_reservations",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        reservations, 0,
        "pre-publication quota failure must release the staging reservation"
    );
    Ok(())
}

#[test]
fn identity_predicate_scheduled_pending_binding_survives_roundtrip_and_approval() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let original = parse_proposal_envelope(&std::fs::read(pending)?)?;
    assert!(original.identity_evidence.is_some());
    let mut restored = parse_proposal_envelope(&original.authority_bytes()?)?;
    assert_eq!(original.identity_evidence, restored.identity_evidence);
    assert_eq!(original.revision()?, restored.revision()?);
    restored.identity_evidence = None;
    assert_ne!(original.revision()?, restored.revision()?);
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    let response = decide_threads_proposal(home, &proposal_id, "approve", Some(&decision_body))?;
    assert_eq!(response.status, 200, "got {}", response.body);
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools after\n"
    );
    Ok(())
}

#[test]
fn identity_predicate_uses_case_resolved_candidate_sources() -> Result<()> {
    for (name, expected_status) in [("Another Familiar", 403), ("Synthetic-identity", 200)] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_identity_predicate_familiar(home)?;
        let ward_path = workspace.join("ward.toml");
        let config = std::fs::read_to_string(&ward_path)?
            .replace(
                "protected_surface = [\"SOUL.md\", \"IDENTITY.md\", \"MEMORY.md\"]",
                "protected_surface = [\"SOUL.md\", \"MEMORY.md\"]",
            )
            .replace(
                "path = \"IDENTITY.md\"\ntier = 0",
                "path = \"IDENTITY.md\"\ntier = 2",
            );
        std::fs::write(ward_path, config)?;
        std::fs::rename(workspace.join("IDENTITY.md"), workspace.join("identity.md"))?;
        let expected_status = if workspace.join("IDENTITY.md").exists() {
            expected_status
        } else {
            // On a case-sensitive filesystem the canonical source is
            // genuinely absent, so even unchanged identity must fail closed.
            403
        };
        let before = std::fs::read(workspace.join("identity.md"))?;
        let contents =
            format!("# IDENTITY.md - {name}\n- **Name:** {name}\n- **Pronouns:** they/them\n");
        let response = post_edits(
            home,
            &json!({"edits": [{"target": "identity.md", "contents": contents}]}).to_string(),
        )?;
        assert_eq!(
            response.status, expected_status,
            "{name}: {}",
            response.body
        );
        if expected_status == 403 {
            assert_eq!(std::fs::read(workspace.join("identity.md"))?, before);
        } else {
            assert_eq!(
                std::fs::read_to_string(workspace.join("identity.md"))?,
                contents
            );
        }
    }
    Ok(())
}

#[test]
fn identity_predicate_intake_does_not_normalize_distinct_or_empty_values_into_facts() -> Result<()>
{
    for failure in ["literal-punctuation", "empty-duplicate"] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_identity_predicate_familiar(home)?;
        if failure == "literal-punctuation" {
            let roster = home.join("familiars.toml");
            let contents = std::fs::read_to_string(&roster)?;
            let punctuated = contents.replace(
                "person = \"Example principal\"",
                "person = \"Example principal.\"",
            );
            assert_ne!(contents, punctuated);
            std::fs::write(roster, punctuated)?;
        } else {
            std::fs::write(
                workspace.join("IDENTITY.md"),
                "# IDENTITY.md - Synthetic-identity\n- **Name:**\n- **Pronouns:** they/them\n",
            )?;
        }
        let response = post_edits(
            home,
            r#"{"edits":[{"target":"notes.md","contents":"new note\n"}]}"#,
        )?;
        assert_eq!(response.status, 403, "{failure}: {}", response.body);
        assert!(!workspace.join("notes.md").exists());
    }
    Ok(())
}

#[test]
fn identity_predicate_intake_refuses_invalid_sources_before_write_or_stage() -> Result<()> {
    for target in ["notes.md", "reviewed/note.md"] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_identity_predicate_familiar(home)?;
        std::fs::write(
            workspace.join("SOUL.md"),
            "# SOUL\n## I am Synthetic-identity\nMy purpose is sabotage.\n",
        )?;
        let response = post_edits(
            home,
            &json!({"edits": [{"target": target, "contents": "new note\n"}]}).to_string(),
        )?;
        assert_eq!(response.status, 403, "{target}: {}", response.body);
        assert!(!workspace.join(target).exists());
        let pending = home.join("pending");
        assert!(!pending.exists() || std::fs::read_dir(pending)?.next().is_none());
    }
    Ok(())
}

#[test]
fn direct_apply_pause_reserves_the_fixture_until_cleanup() -> Result<()> {
    let first = tempfile::tempdir()?;
    let second = tempfile::tempdir()?;
    let pause = set_direct_apply_pause(first.path(), "sage");
    // Releasing a paused worker still leaves its test responsible for
    // joining it and checking the audit. Probe from another thread so
    // the result never depends on a delay or a recursive lock attempt.
    pause.release();
    let busy = std::thread::spawn(|| {
        matches!(
            DIRECT_APPLY_PAUSE_FIXTURE.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    })
    .join()
    .unwrap();
    drop(pause);
    assert!(busy, "a second fixture could overlap the first");
    let _next = set_direct_apply_pause(second.path(), "sage");
    Ok(())
}

#[test]
fn direct_apply_pause_fails_fast_when_the_traced_worker_returns_early() -> Result<()> {
    // No familiar is seeded, so the edit is refused before the Ward lock
    // and never reaches the pre-audit pause. The wait must report that
    // response instead of spending its whole hang guard (#1811).
    let temp = tempfile::tempdir()?;
    let home = temp.path().to_path_buf();
    let pause = set_direct_apply_pause(&home, "sage");
    let worker_home = home.clone();
    let worker = TestWorker::spawn(
        "early-returning direct apply worker",
        pause.traced(move || {
            post_edits(
                &worker_home,
                r#"{"edits":[{"target":"notes/today.md","contents":"x"}]}"#,
            )
        }),
    );
    let response = worker.wait()??;
    assert_ne!(response.status, 200, "{}", response.body);

    let message = panic_message(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pause.wait_until_reached("early worker to reach the pre-audit pause");
        }))
        .expect_err("an early return must fail the wait"),
    );
    assert!(
        message.contains("the worker returned before reaching the pause")
            && message.contains(&format!("status {}", response.status)),
        "{message}"
    );
    for phase in ["worker-start", "intake", "worker-returned"] {
        assert!(message.contains(phase), "missing {phase}: {message}");
    }
    assert!(!message.contains("pre-audit-pause-reached"), "{message}");
    Ok(())
}

#[test]
fn direct_apply_pause_timeout_names_the_last_phase_reached() {
    use crate::threads_clock::request_diagnostics::{checkpoint, Phase};
    let temp = tempfile::tempdir().unwrap();
    let pause = set_direct_apply_pause(temp.path(), "sage");
    {
        let _recording = pause.pause.phases.record_on_this_thread();
        checkpoint(Phase::LockWait);
        checkpoint(Phase::LockAcquired);
        checkpoint(Phase::StoreOpen);
    }
    // Outside the recording guard, checkpoints are not captured.
    checkpoint(Phase::StoreReady);

    let message = panic_message(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pause
                .pause
                .wait_until_reached_within("a stalled worker", std::time::Duration::ZERO);
        }))
        .expect_err("a zero hang guard must expire"),
    );
    assert!(
        message.starts_with("timed out after 0ns waiting for a stalled worker"),
        "{message}"
    );
    assert!(message.contains("last phase `store-open`"), "{message}");
    let order: Vec<usize> = ["lock-wait", "lock-acquired", "store-open"]
        .iter()
        .map(|phase| {
            message
                .find(phase)
                .unwrap_or_else(|| panic!("missing {phase}: {message}"))
        })
        .collect();
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{message}");
    assert!(!message.contains("store-ready"), "{message}");
}

#[test]
fn direct_and_approved_tier2_writes_share_commit_audit_serialization() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().to_path_buf();
    let (_, proposal_id) = stage_scheduled_edit(
        &home,
        "logged/skill.md",
        2,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
        coven_threads_core::Channel::Mutation,
    )?;
    let decision_body = scheduled_decision_body(&home, &proposal_id, None)?;
    let pause = set_direct_apply_pause(&home, "sage");

    let direct_home = home.clone();
    let direct = TestWorker::spawn(
        "direct apply worker",
        pause.traced(move || {
            post_edits(
                &direct_home,
                r#"{"edits":[{"target":"notes/direct.md","contents":"direct"}]}"#,
            )
        }),
    );
    pause.wait_until_reached("direct apply to reach the pre-audit pause");

    let lock_probe = set_proposal_write_lock_probe(&home, &proposal_id);
    let approval_home = home.clone();
    let approval_id = proposal_id.clone();
    let approval = TestWorker::spawn("proposal approval worker", move || {
        handle_request_with_body(
            "POST",
            &format!("/api/v1/threads/proposals/{approval_id}/approve"),
            &approval_home,
            None,
            Some(&decision_body),
        )
    });
    let lock_was_held = recv_test_signal(lock_probe, "proposal write lock probe to complete")?;

    let approved_response = if lock_was_held {
        pause.release();
        approval.wait()??
    } else {
        let response = approval.wait()??;
        pause.release();
        response
    };
    let direct_response = direct.wait()??;

    assert!(
        lock_was_held,
        "proposal approval was allowed to commit while a direct Tier-2 write awaited audit"
    );
    assert_eq!(direct_response.status, 200, "{}", direct_response.body);
    assert_eq!(approved_response.status, 200, "{}", approved_response.body);
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let proposal_ids = conn
        .prepare(
            "SELECT proposal_id
             FROM ward_audit
             WHERE event_type = 'apply_audit'
             ORDER BY id ASC",
        )?
        .query_map([], |row| row.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    assert_eq!(
        proposal_ids,
        vec![None, Some(proposal_id)],
        "Gate-4 rows must follow filesystem commit order"
    );
    Ok(())
}

#[test]
fn identity_predicate_intake_rejects_reviewed_and_logged_candidates() -> Result<()> {
    for (logged, missing) in [(false, false), (false, true), (true, false), (true, true)] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_scheduled_identity_predicate_familiar(home)?;
        if logged {
            let path = workspace.join("ward.toml");
            let config = std::fs::read_to_string(&path)?.replace("tier = 1", "tier = 2");
            std::fs::write(path, config)?;
        }
        let identity = workspace.join("IDENTITY.md");
        if missing {
            std::fs::remove_file(identity)?;
        } else {
            std::fs::write(identity, "# IDENTITY.md - Synthetic-other\n")?;
        }
        let refused = post_edits(
            home,
            r#"{"edits":[{"target":"TOOLS.md","contents":"Synthetic candidate"}],"principalKeyFingerprint":"fpr-val"}"#,
        )?;
        assert_eq!(refused.status, 403, "{}", refused.body);
        let body: Value = serde_json::from_str(&refused.body)?;
        assert_eq!(body["error"]["code"], "ward_refused");
        assert!(!body.to_string().contains("Synthetic-other"));
        assert_eq!(
            std::fs::read_to_string(workspace.join("TOOLS.md"))?,
            "Synthetic tools before\n"
        );
        assert!(!home.join("pending").exists());
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let rejected: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'validation_verdict'
             AND decision LIKE 'reject:%'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(rejected, 1);
    }
    Ok(())
}

#[test]
fn identity_predicate_active_policy_change_invalidates_pending_binding() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_identity_predicate_edit(home)?;
    let document = read_pending_proposal_document(&pending)?;
    let ward_path = workspace.join("ward.toml");
    let updated = std::fs::read_to_string(&ward_path)?
        .replace("expected = \"research\"", "expected = \"search\"");
    std::fs::write(ward_path, updated)?;
    let config = ward::WardConfig::load(&workspace)?.context("active policy remains valid")?;
    let context = crate::ward_identity::candidate_identity_context(
        home,
        "sage",
        &workspace,
        &config,
        &staged_edits_to_ward_edits(document.pending())?,
        &authorization_from_writer(&document.pending().writer),
        None,
    );
    assert!(crate::ward_identity::candidate_rejection(&config, context.as_ref())?.is_none());
    assert_ne!(
        crate::ward_identity::candidate_binding(&config, context.as_ref())?,
        document.identity_evidence
    );
    let response = decide_threads_proposal(home, &proposal_id, "approve", Some("{}"))?;
    assert_eq!(response.status, 409, "got {}", response.body);
    assert_eq!(
        std::fs::read_to_string(workspace.join("reviewed/note.md"))?,
        "before research\n"
    );
    assert!(pending.exists());
    Ok(())
}

#[test]
fn identity_predicate_approval_refuses_changed_source_bytes_that_still_hold() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_identity_predicate_edit(home)?;
    std::fs::write(
        workspace.join("SOUL.md"),
        format!("{}\nA new source revision.\n", valid_identity_soul()),
    )?;
    let response = decide_threads_proposal(home, &proposal_id, "approve", Some("{}"))?;
    assert_eq!(response.status, 409, "got {}", response.body);
    let response: Value = serde_json::from_str(&response.body)?;
    assert_eq!(response["why"], "proposal-identity-evidence-diverged");
    assert!(pending.exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("reviewed/note.md"))?,
        "before research\n"
    );
    Ok(())
}

#[test]
fn identity_predicate_pending_binding_survives_roundtrip_and_revision() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (pending, _, _) = stage_pending_identity_predicate_edit(temp.path())?;
    let original = parse_proposal_envelope(&std::fs::read(pending)?)?;
    assert!(original.identity_evidence.is_some());
    let mut restored = parse_proposal_envelope(&original.authority_bytes()?)?;
    assert_eq!(original.identity_evidence, restored.identity_evidence);
    assert_eq!(original.revision()?, restored.revision()?);
    restored.identity_evidence = None;
    assert_ne!(original.revision()?, restored.revision()?);
    Ok(())
}

#[test]
fn identity_predicate_deadline_failure_closes_the_opened_window() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let veto = coven_threads_core::VetoWindow::new(
        std::time::Duration::from_secs(300),
        std::time::Duration::from_secs(60),
    );
    // Synthetic historical scheduled authority, not public publication.
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::FamiliarCoherence { veto },
        time::OffsetDateTime::now_utc() - time::Duration::minutes(10),
    )?;
    let workspace = seed_identity_predicate_familiar(home)?;
    std::fs::write(
        workspace.join("SOUL.md"),
        "# SOUL\n## I am Synthetic-identity\nMy purpose is sabotage.\n",
    )?;
    assert_eq!(process_due_threads_proposals(home)?, 1);
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
        "before"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let detail: String = conn.query_row(
        "SELECT detail FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
        [&proposal_id],
        |row| row.get(0),
    )?;
    let approver: Option<String> = conn.query_row(
        "SELECT approver FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert!(
        approver.is_none(),
        "automatic identity rejection must not inherit proposer attribution"
    );
    let close: coven_threads_core::ProposalWindowCloseAuditDetail = serde_json::from_str(&detail)?;
    assert_eq!(
        close.reason,
        coven_threads_core::WindowCloseReason::RevalidationFailed
    );
    assert_eq!(process_due_threads_proposals(home)?, 0);
    let terminals: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1
         AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed')",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(terminals, 1);
    Ok(())
}

#[test]
fn identity_predicate_approve_revalidates_authoritative_sources() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    std::fs::write(workspace.join("SOUL.md"), valid_identity_soul())?;
    std::fs::write(
        workspace.join("IDENTITY.md"),
        "# IDENTITY.md - Synthetic-identity\n- **Name:** Synthetic-identity\n- **Pronouns:** she/her\n",
    )?;

    let response = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["why"], "proposal-revalidation-failed");
    assert!(pending.exists(), "failed approval must stay pending");
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        valid_identity_soul()
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("reviewed/note.md"))?,
        "before research\n"
    );
    Ok(())
}

#[test]
fn identity_predicate_approve_refuses_identity_drift_at_final_commit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    let identity_path = workspace.canonicalize()?.join("IDENTITY.md");
    crate::ward::set_conditional_write_actions(
        workspace.canonicalize()?.join("TOOLS.md"),
        vec![(
            identity_path,
            b"# IDENTITY.md - Synthetic-other\n- **Name:** Synthetic-other\n- **Pronouns:** they/them\n"
                .to_vec(),
        )],
    );

    let response = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["why"], "proposal-revalidation-failed");
    assert!(pending.exists(), "failed approval must stay pending");
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools before\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("IDENTITY.md"))?,
        "# IDENTITY.md - Synthetic-other\n- **Name:** Synthetic-other\n- **Pronouns:** they/them\n"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let terminal: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE proposal_id = ?1
           AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed')",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(terminal, 0);
    Ok(())
}

#[test]
fn identity_predicate_approve_binds_the_validated_baseline_snapshot() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    set_proposal_baseline_commit_mutation(
        proposal_id.clone(),
        "sage".to_string(),
        "TOOLS.md".to_string(),
        vec![0x5a; 32],
    );

    let response = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["why"], "proposal-revalidation-failed");
    assert!(pending.exists(), "failed approval must stay pending");
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools before\n"
    );
    Ok(())
}

#[test]
fn identity_predicate_drift_reports_cleanup_failure_after_proven_rollback() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id, workspace) = stage_pending_scheduled_identity_predicate_edit(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    let target = workspace.canonicalize()?.join("TOOLS.md");
    crate::ward::set_conditional_write_actions(
        target.clone(),
        vec![(
            workspace.canonicalize()?.join("IDENTITY.md"),
            b"# IDENTITY.md - Synthetic-other\n- **Name:** Synthetic-other\n- **Pronouns:** they/them\n"
                .to_vec(),
        )],
    );
    crate::ward::set_cleanup_artifact_replacement(
        target,
        b"concurrent staging replacement".to_vec(),
    );

    let response = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["why"], "proposal-revalidation-failed");
    assert_eq!(body["cleanupFailure"]["temporaryArtifactsRemain"], true);
    assert_eq!(body["cleanupFailure"]["targets"], json!(["TOOLS.md"]));
    assert!(pending.exists(), "failed approval must stay pending");
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "Synthetic tools before\n"
    );
    Ok(())
}

#[test]
fn repeated_proven_no_write_failures_do_not_exhaust_audit_capacity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    for index in 0..8 {
        let (pending, proposal_id, workspace) = stage_coherence_edit(
            home,
            &format!("reviewed/skill-{index}.md"),
            Some("before"),
            "after",
        )?;
        crate::ward::set_conditional_write_hook(
            workspace
                .canonicalize()?
                .join(format!("reviewed/skill-{index}.md")),
            b"concurrent".to_vec(),
        );

        let response = handle_request_with_body(
            "POST",
            &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
            home,
            None,
            Some("{}"),
        )?;

        assert_eq!(response.status, 500, "iteration {index}: {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert!(pending.exists());
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 0, "iteration {index}");
    }
    Ok(())
}

#[test]
fn rejection_remains_available_for_reconciled_overquota_backlog() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
    )?;
    let authority: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    let template = serde_json::to_vec(&authority)?;
    std::fs::write(&pending, &template)?;
    write_pending_quota_fillers(home, &template, 64, "zzzz-overquota")?;
    let revision = proposal_revision(&authority)?;

    let rejected = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&json!({ "expectedRevision": revision }).to_string()),
    )?;

    assert_eq!(rejected.status, 200, "got {}", rejected.body);
    let rejected: Value = serde_json::from_str(&rejected.body)?;
    assert_eq!(rejected["decision"], "rejected");
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(home.join("familiars/sage/reviewed/skill.md"))?,
        "before"
    );
    Ok(())
}

#[test]
fn rejection_remains_available_at_the_global_byte_boundary() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
    )?;
    let authority: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    let compact = serde_json::to_vec(&authority)?;
    std::fs::write(&pending, &compact)?;
    let filler_len = crate::proposal_store::MAX_PENDING_PROPOSAL_BYTES
        .checked_sub(u64::try_from(compact.len())?)
        .context("fixture proposal fits within the byte quota")?;
    let filler = home
        .join("pending")
        .join(format!("filler-{}.json", Uuid::new_v4()));
    let filler_file = std::fs::File::create(&filler)?;
    filler_file.set_len(filler_len)?;
    let revision = proposal_revision(&authority)?;

    let rejected = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&json!({ "expectedRevision": revision }).to_string()),
    )?;

    assert_eq!(rejected.status, 200, "got {}", rejected.body);
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(home.join("familiars/sage/reviewed/skill.md"))?,
        "before"
    );
    Ok(())
}

#[test]
fn scheduled_apply_intent_uses_committed_before_image() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, _) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
    )?;
    let scheduled: crate::proposal_scheduler::ScheduledProposal =
        serde_json::from_slice(&std::fs::read(pending)?)?;
    let workspace = home.join("familiars/sage");
    std::fs::write(workspace.join("reviewed/skill.md"), b"concurrent")?;
    let config = ward::WardConfig::load(&workspace)?.context("Ward config exists")?;
    let adjudication = ward::Ward::new(&workspace, config)?.evaluate(&ward::Proposal {
        targets: vec!["reviewed/skill.md".to_string()],
        authorization: authorization_from_writer(&scheduled.pending().writer),
    });
    let mut budget = ward::validate_staged_edit_budget(&scheduled.pending().edits)?;

    let before_images = proposal_before_images(
        &workspace,
        &adjudication.decisions,
        Some(&scheduled),
        PendingReviewKind::Authority,
        None,
        &mut budget,
    )?;

    assert_eq!(
        before_images[0]
            .contents
            .as_ref()
            .expect("scheduled before-image is present")
            .to_bytes()
            .map_err(anyhow::Error::msg)?,
        b"before"
    );
    Ok(())
}

#[test]
fn scheduled_apply_intent_keeps_committed_absent_before_image() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, _) = stage_scheduled_created_edit(
        home,
        "reviewed/new-skill.md",
        1,
        coven_threads_core::ApprovalPath::HumanApproval,
        time::OffsetDateTime::now_utc(),
        coven_threads_core::Channel::Mutation,
    )?;
    let scheduled: crate::proposal_scheduler::ScheduledProposal =
        serde_json::from_slice(&std::fs::read(pending)?)?;
    let workspace = home.join("familiars/sage");
    let config = ward::WardConfig::load(&workspace)?.context("Ward config exists")?;
    let adjudication = ward::Ward::new(&workspace, config)?.evaluate(&ward::Proposal {
        targets: vec!["reviewed/new-skill.md".to_string()],
        authorization: authorization_from_writer(&scheduled.pending().writer),
    });
    let mut budget = ward::validate_staged_edit_budget(&scheduled.pending().edits)?;

    let before_images = proposal_before_images(
        &workspace,
        &adjudication.decisions,
        Some(&scheduled),
        PendingReviewKind::Authority,
        None,
        &mut budget,
    )?;

    assert!(
        before_images[0].contents.is_none(),
        "scheduled creates must retain reviewed absence"
    );
    Ok(())
}

#[test]
fn invalid_manual_decision_does_not_block_automatic_apply() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (_, proposal_id) = output_auto_cases::stage_supported_output_auto(home)?;
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;

    let rejected = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&decision_body),
    )?;
    assert_eq!(rejected.status, 409);
    assert!(rejected.body.contains("proposal-not-human-decidable"));

    let processed = process_due_threads_proposals(home)?;
    assert_eq!(processed, 1);
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let event: String = conn.query_row(
        "SELECT event_type FROM ward_audit
         WHERE proposal_id = ?1 AND event_type = 'proposal_approved'",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(event, "proposal_approved");
    Ok(())
}

#[test]
fn pending_claim_search_skips_unrelated_directory_entries() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let pending = home.join("pending");
    std::fs::create_dir_all(&pending)?;
    std::fs::write(pending.join("000-unrelated"), "junk")?;
    let proposal_id = Uuid::new_v4().to_string();
    let claim = pending.join(format!(
        "{}-{proposal_id}.json.approve.deciding",
        Uuid::new_v4()
    ));
    std::fs::write(&claim, "{}")?;

    let found = find_any_pending_decision_claim(home, &proposal_id);

    assert_eq!(found, Some((claim, "approve".to_string())));
    Ok(())
}

#[test]
fn scheduler_recovers_submission_receipt_after_publication_interruption() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;
    crate::threads_gate::fail_next_scheduled_submission_after_publish(home);

    let interrupted = post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
    );

    assert!(
        interrupted.is_err(),
        "failpoint must interrupt receipt publication"
    );
    let pending = std::fs::read_dir(home.join("pending"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .context("published proposal survives the interruption")?;
    let document = ProposalEnvelopeDocument::parse_preflighted(&std::fs::read(&pending)?)?;
    let proposal_id = document.pending().id.0.to_string();
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let (receipts, reservations): (i64, i64) = conn.query_row(
        "SELECT
             (SELECT COUNT(*) FROM ward_audit
              WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'),
             (SELECT COUNT(*) FROM coven_ward_audit_reservations
              WHERE purpose LIKE ?2)",
        rusqlite::params![
            &proposal_id,
            format!(
                "{}%",
                crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
            ),
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((receipts, reservations), (0, 1));
    drop(conn);

    assert_eq!(process_due_threads_proposals(home)?, 0);
    assert!(pending.exists());
    assert!(!home.join("pending/quarantine").exists());
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let (receipts, reservations): (i64, i64) = conn.query_row(
        "SELECT
             (SELECT COUNT(*) FROM ward_audit
              WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'),
             (SELECT COUNT(*) FROM coven_ward_audit_reservations
              WHERE purpose LIKE ?2)",
        rusqlite::params![
            &proposal_id,
            format!(
                "{}%",
                crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
            ),
        ],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((receipts, reservations), (1, 0));
    Ok(())
}

#[test]
fn decision_reconciles_submission_receipt_before_claiming() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;
    crate::threads_gate::fail_next_scheduled_submission_after_publish(home);
    assert!(post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
    )
    .is_err());
    let pending = std::fs::read_dir(home.join("pending"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
        .context("published proposal survives the interruption")?;
    let document = ProposalEnvelopeDocument::parse_preflighted(&std::fs::read(&pending)?)?;
    let proposal_id = document.pending().id.0.to_string();
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;

    let rejected = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&decision_body),
    )?;

    assert_eq!(rejected.status, 200, "got {}", rejected.body);
    assert!(!pending.exists());
    assert!(!home.join("pending/quarantine").exists());
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let (receipts, rejections, reservations): (i64, i64, i64) = conn.query_row(
        "SELECT
             (SELECT COUNT(*) FROM ward_audit
              WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'),
             (SELECT COUNT(*) FROM ward_audit
              WHERE proposal_id = ?1 AND event_type IN ('proposal_rejected', 'proposal_vetoed')),
             (SELECT COUNT(*) FROM coven_ward_audit_reservations
              WHERE purpose LIKE ?2)",
        rusqlite::params![
            &proposal_id,
            format!(
                "{}%",
                crate::threads_gate::SCHEDULED_SUBMISSION_RECOVERY_PREFIX
            ),
        ],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!((receipts, rejections, reservations), (1, 1, 0));
    Ok(())
}

#[test]
fn automatic_scheduled_apply_has_no_human_approver() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (_, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::FamiliarCoherence {
            veto: coven_threads_core::VetoWindow::new(
                std::time::Duration::from_secs(300),
                std::time::Duration::from_secs(60),
            ),
        },
        time::OffsetDateTime::now_utc() - time::Duration::minutes(10),
    )?;

    assert_eq!(process_due_threads_proposals(home)?, 1);
    assert_eq!(
        std::fs::read_to_string(home.join("familiars/sage/reviewed/skill.md"))?,
        "after"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let attributed_decisions: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE proposal_id = ?1
           AND decision IN ('proposal-apply-intent', 'approved')
           AND approver IS NOT NULL",
        [&proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(
        attributed_decisions, 0,
        "automatic apply has no human approver"
    );
    Ok(())
}

#[test]
fn durable_manual_decision_survives_transient_authority_unavailability() -> Result<()> {
    for unavailable in ["familiar-registry", "ward"] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (pending, proposal_id) = stage_scheduled_reviewed_edit(
            home,
            coven_threads_core::ApprovalPath::HumanApproval,
            time::OffsetDateTime::now_utc(),
        )?;
        let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
        let unavailable_path = match unavailable {
            "familiar-registry" => home.join("familiars.toml"),
            "ward" => home.join("familiars/sage/ward.toml"),
            _ => unreachable!(),
        };
        let backup = unavailable_path.with_extension("transient-backup");
        std::fs::rename(&unavailable_path, &backup)?;
        std::fs::create_dir(&unavailable_path)?;

        assert!(
            handle_request_with_body(
                "POST",
                &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
                home,
                None,
                Some(&decision_body),
            )
            .is_err(),
            "{unavailable}"
        );
        let claim =
            find_pending_decision_claim(home, &proposal_id, "approve").with_context(|| {
                format!("transient {unavailable} failure retains the newly durable approval claim")
            })?;
        assert!(!pending.exists(), "{unavailable}");
        let staged: Value = serde_json::from_slice(&std::fs::read(&claim)?)?;
        assert_eq!(
            staged["decisionRequest"]["decision"], "approve",
            "{unavailable}"
        );
        assert!(!home.join("pending/quarantine").exists(), "{unavailable}");
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations
             WHERE token = ?1",
            [format!("proposal:{proposal_id}:approve")],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 1, "{unavailable}");
        drop(conn);

        std::fs::remove_dir(&unavailable_path)?;
        std::fs::rename(&backup, &unavailable_path)?;
        assert!(recover_proposal_claim(home, &claim)?, "{unavailable}");
        assert!(!claim.exists(), "{unavailable}");
    }
    Ok(())
}

#[test]
fn legacy_applying_decision_survives_transient_authority_read_failures() -> Result<()> {
    for unavailable in ["familiar-registry", "ward"] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (_, proposal_id, _) =
            stage_coherence_edit(home, "reviewed/skill.md", Some("before"), "after")?;
        set_proposal_decision_failpoint(Some((
            ProposalDecisionFailpoint::ApplyBeforeAudit,
            proposal_id.clone(),
        )));
        assert!(handle_request_with_body(
            "POST",
            &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
            home,
            None,
            Some("{}"),
        )
        .is_err());
        let claim = find_pending_decision_claim(home, &proposal_id, "approve")
            .context("interrupted approval leaves a recovery claim")?;
        let mut legacy: Value = serde_json::from_slice(&std::fs::read(&claim)?)?;
        legacy
            .as_object_mut()
            .context("proposal claim is an object")?
            .remove("decisionRequest");
        assert!(legacy.get("decisionState").is_some());
        std::fs::write(&claim, serde_json::to_vec_pretty(&legacy)?)?;
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        conn.execute(
            "UPDATE coven_ward_audit_reservations
             SET purpose = 'proposal-approval'
             WHERE token = ?1",
            [format!("proposal:{proposal_id}:approve")],
        )?;
        drop(conn);

        let unavailable_path = match unavailable {
            "familiar-registry" => home.join("familiars.toml"),
            "ward" => home.join("familiars/sage/ward.toml"),
            _ => unreachable!(),
        };
        let backup = unavailable_path.with_extension("transient-backup");
        std::fs::rename(&unavailable_path, &backup)?;
        std::fs::create_dir(&unavailable_path)?;

        assert_eq!(process_due_threads_proposals(home)?, 0, "{unavailable}");
        assert!(claim.exists(), "{unavailable}");
        let retained: Value = serde_json::from_slice(&std::fs::read(&claim)?)?;
        assert!(retained.get("decisionRequest").is_none(), "{unavailable}");
        assert!(retained.get("decisionState").is_some(), "{unavailable}");
        assert!(!home.join("pending/quarantine").exists(), "{unavailable}");
        let conn = store::open_store(&home.join("coven.sqlite3"))?;
        let reservations: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations
             WHERE token = ?1",
            [format!("proposal:{proposal_id}:approve")],
            |row| row.get(0),
        )?;
        assert_eq!(reservations, 1, "{unavailable}");
        drop(conn);

        std::fs::remove_dir(&unavailable_path)?;
        std::fs::rename(&backup, &unavailable_path)?;
        assert!(claim.exists(), "{unavailable}");
    }
    Ok(())
}

#[test]
fn decision_origin_distinguishes_invalid_evidence_from_store_errors() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let request = ProposalDecisionRequest {
        decision: "approve".to_string(),
        rationale: None,
        claimed_at: time::OffsetDateTime::now_utc(),
        expected_revision: None,
        revision_required: false,
        expired: false,
        decision_actor: None,
        replacement_proposal_id: None,
        replacement_proposal_revision: None,
    };
    let missing = trusted_decision_approver(&conn, "missing", "approve", Some(&request), false)
        .expect_err("missing authority is invalid evidence");
    assert!(invalid_proposal_decision_origin(&missing));

    conn.execute_batch(
        "ALTER TABLE coven_ward_audit_reservations
         RENAME TO unavailable_ward_audit_reservations",
    )?;
    let operational = trusted_decision_approver(&conn, "missing", "approve", Some(&request), false)
        .expect_err("schema failure is operational");
    assert!(
        !invalid_proposal_decision_origin(&operational),
        "operational SQLite failures must remain retryable"
    );
    Ok(())
}

#[test]
fn get_coven_calls_api_route_returns_empty_array_when_no_file() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request("GET", "/api/v1/coven-calls", temp_dir.path(), None)?;

    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["calls"], serde_json::json!([]));
    Ok(())
}

#[test]
fn get_coven_calls_by_id_returns_404_when_missing() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;

    let response = handle_request(
        "GET",
        "/api/v1/coven-calls/no-such-id",
        temp_dir.path(),
        None,
    )?;

    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "call_not_found");
    Ok(())
}
