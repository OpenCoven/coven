use super::*;

#[test]
fn afs_receipt_requires_versioned_owner_ipc() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let route = "/afs/sessions/afs-example/receipt";
    for (path, authority) in [
        (route.to_string(), RequestAuthority::OwnerLocalIpc),
        (format!("/api/v1{route}"), RequestAuthority::Tcp),
    ] {
        let response = handle_request_with_runtime_and_authority(
            "GET",
            &path,
            temp.path(),
            None,
            None,
            &NoopSessionRuntime,
            authority,
        )?;
        assert_eq!(response.status, 404);
    }
    assert_eq!(
        handle_request("GET", &format!("/api/v1{route}"), temp.path(), None)?.status,
        400
    );
    Ok(())
}

#[test]
fn health_advertises_the_afs_capability_set() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let response = handle_request("GET", "/api/v1/health", temp.path(), None)?;
    assert!(response.body.contains(r#""afs":true"#));
    // A client must be able to see whether mounting is available rather
    // than discovering it from a failed request. What health reports is
    // whatever backend detection found — asserting a constant here would
    // pass or fail on where the test binary happens to sit relative to the
    // export helper, which is not the contract.
    let expected = match crate::afs_mount::backend() {
        Some(backend) => format!(r#""afsMount":"{backend}""#),
        None => r#""afsMount":false"#.to_string(),
    };
    assert!(response.body.contains(&expected), "{}", response.body);
    assert!(response.body.contains(r#""afsCommit":true"#));
    assert!(response.body.contains(r#""afsCommitDryRun":true"#));
    assert!(response.body.contains(r#""sessionLaunchPolicy":true"#));
    Ok(())
}

#[test]
fn afs_session_create_get_and_list_round_trip() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = afs_project(temp.path());
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root, "issueRef": "OpenCoven/coven#684" }).to_string()),
    )?;
    assert_eq!(created.status, 201);
    let view: serde_json::Value = serde_json::from_str(&created.body)?;
    let id = view["id"].as_str().unwrap().to_string();
    assert_eq!(view["state"], "open");
    assert_eq!(view["binding"]["issueRef"], "OpenCoven/coven#684");

    let fetched = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}"),
        temp.path(),
        None,
    )?;
    assert_eq!(fetched.status, 200);

    let listed = handle_request("GET", "/api/v1/afs/sessions", temp.path(), None)?;
    let listed: serde_json::Value = serde_json::from_str(&listed.body)?;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    Ok(())
}

#[test]
fn afs_routes_report_structured_errors() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let missing = handle_request("GET", "/api/v1/afs/sessions/afs-nope", temp.path(), None)?;
    assert_eq!(missing.status, 404);
    assert!(missing.body.contains(r#""code":"afs.session_not_found""#));

    let root = afs_project(temp.path());
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root }).to_string()),
    )?;
    let id = serde_json::from_str::<serde_json::Value>(&created.body)?["id"]
        .as_str()
        .unwrap()
        .to_string();

    // Discard is destructive, so it refuses without an explicit confirm.
    let unconfirmed = handle_request_with_body(
        "POST",
        &format!("/api/v1/afs/sessions/{id}/discard"),
        temp.path(),
        None,
        Some("{}"),
    )?;
    assert_eq!(unconfirmed.status, 400);

    // Where no backend exists the route refuses through the same envelope
    // the capability flags predict. Where one does, this test does not
    // mount: a real mount belongs in a test that can also unmount, and a
    // stray NFS mount left behind by a unit test is worse than the
    // coverage is worth.
    if crate::afs_mount::backend().is_none() {
        let mount = handle_request_with_body(
            "POST",
            &format!("/api/v1/afs/sessions/{id}/mount"),
            temp.path(),
            None,
            Some("{}"),
        )?;
        assert_eq!(mount.status, 501);
        assert!(mount.body.contains("afs.mount_unsupported"));
    }

    // Unmount is idempotent: asking an unmounted session to unmount is the
    // state the caller wanted, so it succeeds rather than inventing an
    // error code the §3.4 table does not have. It answers even where mount
    // itself is unsupported — a daemon that lost its backend still has to
    // be able to take down a mount an earlier build made.
    let unmount = handle_request(
        "DELETE",
        &format!("/api/v1/afs/sessions/{id}/mount"),
        temp.path(),
        None,
    )?;
    assert_eq!(unmount.status, 200);
    assert!(unmount.body.contains(r#""unmounted":false"#));

    // An unknown session is not found rather than a cheerful no-op.
    let ghost = handle_request(
        "DELETE",
        "/api/v1/afs/sessions/afs-nope/mount",
        temp.path(),
        None,
    )?;
    assert_eq!(ghost.status, 404);
    assert!(ghost.body.contains("afs.session_not_found"));

    // DELETE is routed for mount alone; discard stays a POST (§3.2).
    let wrong_verb = handle_request(
        "DELETE",
        &format!("/api/v1/afs/sessions/{id}/discard"),
        temp.path(),
        None,
    )?;
    assert_eq!(wrong_verb.status, 404);

    // Commit is wired and reports its refusals through the same envelope.
    // This project root is not a git repository, so it has no base commit
    // to materialize against.
    let commit = handle_request_with_body(
        "POST",
        &format!("/api/v1/afs/sessions/{id}/commit"),
        temp.path(),
        None,
        Some("{}"),
    )?;
    assert_eq!(commit.status, 409);
    assert!(commit.body.contains("afs.base_diverged"));

    // A dry run reports the same refusal through the same envelope, so a
    // client previewing a commit reads one contract, not two.
    let preview = handle_request_with_body(
        "POST",
        &format!("/api/v1/afs/sessions/{id}/commit"),
        temp.path(),
        None,
        Some(&json!({ "dryRun": true }).to_string()),
    )?;
    assert_eq!(preview.status, 409);
    assert!(preview.body.contains("afs.base_diverged"));

    let confirmed = handle_request_with_body(
        "POST",
        &format!("/api/v1/afs/sessions/{id}/discard"),
        temp.path(),
        None,
        Some(&json!({ "confirm": true }).to_string()),
    )?;
    assert_eq!(confirmed.status, 200);
    Ok(())
}

#[test]
fn afs_timeline_paginates_and_rejects_a_bad_limit() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = afs_project(temp.path());
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root }).to_string()),
    )?;
    let id = serde_json::from_str::<serde_json::Value>(&created.body)?["id"]
        .as_str()
        .unwrap()
        .to_string();
    handle_request_with_body(
        "POST",
        &format!("/api/v1/afs/sessions/{id}/join"),
        temp.path(),
        None,
        Some(&json!({ "familiarId": "echo" }).to_string()),
    )?;

    let timeline = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/timeline?since=0&limit=10"),
        temp.path(),
        None,
    )?;
    let timeline: serde_json::Value = serde_json::from_str(&timeline.body)?;
    assert_eq!(timeline["entries"][0]["op"], "join");
    assert_eq!(timeline["entries"][0]["familiarId"], "echo");
    assert_eq!(timeline["hasMore"], false);

    let bad = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/timeline?limit=0"),
        temp.path(),
        None,
    )?;
    assert_eq!(bad.status, 400);
    Ok(())
}

#[test]
fn afs_diff_query_path_is_percent_decoded_and_returns_file_diff_view() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = afs_project(temp.path());
    std::fs::write(
        Path::new(&root).join("space name.txt"),
        "alpha\nbeta\ngamma\n",
    )?;
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root }).to_string()),
    )?;
    let session: serde_json::Value = serde_json::from_str(&created.body)?;
    let id = session["id"].as_str().unwrap().to_string();

    let mut overlay = afs_overlay_for(temp.path(), &session);
    overlay.write_file("/space name.txt", b"alpha\nbeta changed\ngamma\n")?;

    let change_list = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/diff"),
        temp.path(),
        None,
    )?;
    assert_eq!(change_list.status, 200);
    let change_list: serde_json::Value = serde_json::from_str(&change_list.body)?;
    assert!(change_list.get("changes").is_some());
    assert!(change_list.get("patch").is_none());

    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", "/space name.txt")
        .finish();
    let response = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/diff?{query}"),
        temp.path(),
        None,
    )?;
    assert_eq!(response.status, 200);
    let response: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(response["path"], "/space name.txt");
    assert_eq!(response["binary"], false);
    assert_eq!(response["truncated"], false);
    assert!(response["patch"]
        .as_str()
        .unwrap()
        .contains("+beta changed"));
    Ok(())
}

#[test]
fn afs_diff_query_path_missing_returns_structured_not_found() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = afs_project(temp.path());
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root }).to_string()),
    )?;
    let session: serde_json::Value = serde_json::from_str(&created.body)?;
    let id = session["id"].as_str().unwrap().to_string();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", "/missing.txt")
        .finish();

    let response = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/diff?{query}"),
        temp.path(),
        None,
    )?;
    assert_eq!(response.status, 404);
    assert!(response.body.contains(r#""code":"afs.path_not_found""#));
    assert!(response.body.contains("/missing.txt"));
    Ok(())
}

#[test]
fn afs_diff_query_path_directory_returns_structured_client_error() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = afs_project(temp.path());
    let created = handle_request_with_body(
        "POST",
        "/api/v1/afs/sessions",
        temp.path(),
        None,
        Some(&json!({ "projectRoot": root }).to_string()),
    )?;
    let session: serde_json::Value = serde_json::from_str(&created.body)?;
    let id = session["id"].as_str().unwrap().to_string();
    let mut delta =
        coven_afs::AgentFs::create(temp.path().join("afs/sessions").join(format!("{id}.db")))?;
    delta.mkdir_p("/fresh")?;
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("path", "/fresh")
        .finish();

    let response = handle_request(
        "GET",
        &format!("/api/v1/afs/sessions/{id}/diff?{query}"),
        temp.path(),
        None,
    )?;
    assert_eq!(response.status, 400);
    assert!(response.body.contains(r#""code":"afs.path_not_file""#));
    assert!(response.body.contains("/fresh"));
    Ok(())
}

#[test]
fn travel_delta_upload_appends_results_without_overwriting_canonical_memory() -> anyhow::Result<()>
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
    let source_hub_id = profile["sourceHub"]["hubId"].as_str().unwrap();
    let memory_revision = profile["sourceRevision"]["memoryRevision"]
        .as_str()
        .unwrap();
    let loop_revision = profile["sourceRevision"]["loopRevision"].as_str().unwrap();
    let delta_body = serde_json::json!({
        "profileId": profile_id,
        "sourceHubId": source_hub_id,
        "sourceRevision": {
            "memoryRevision": memory_revision,
            "loopRevision": loop_revision
        },
        "clientId": "laptop-1",
        "events": [{"id":"event-1","kind":"assistant","text":"offline result"}],
        "artifacts": [{"id":"artifact-1","kind":"summary"}],
        "proposedMemoryAdditions": [{"path":"MEMORY.md","text":"append this"}],
        "canonicalMemoryOverwrite": {"path":"MEMORY.md","text":"replace everything"}
    });

    let response = handle_request_with_body(
        "POST",
        "/api/v1/travel/deltas",
        temp_dir.path(),
        None,
        Some(&delta_body.to_string()),
    )?;

    assert_eq!(response.status, 202);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert!(body["deltaId"].as_str().unwrap().starts_with("delta_"));
    assert_eq!(body["state"], "hub_resumed");
    assert_eq!(body["acceptedEvents"], 1);
    assert_eq!(body["acceptedArtifacts"], 1);
    assert_eq!(body["memoryReviewState"], "queued");
    assert_eq!(body["canonicalMemoryOverwriteApplied"], false);
    assert!(body["hubRevision"]["memoryRevision"]
        .as_str()
        .unwrap()
        .starts_with("mem_"));
    Ok(())
}

#[test]
fn launch_policy_request_accepts_exact_workspace_write_and_canonicalizes_dirs() -> anyhow::Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    let artifacts = project_root.join("artifacts");
    let mission_workspace = temp_dir.path().join("mission-workspace");
    std::fs::create_dir_all(&artifacts)?;
    std::fs::create_dir_all(&mission_workspace)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "launchPolicy": {
            "approval": "never",
            "sandbox": "workspace-write",
            "addDirs": [artifacts, mission_workspace, artifacts]
        },
        "prompt": "write artifacts/primary.md"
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
    let launch = &runtime.launches.borrow()[0];
    assert_eq!(
        launch.launch_policy,
        Some(LaunchPolicy::unattended_workspace_write(vec![
            project::canonical_project_root(&artifacts)?
                .to_string_lossy()
                .into_owned(),
            project::canonical_project_root(&mission_workspace)?
                .to_string_lossy()
                .into_owned(),
        ]))
    );
    Ok(())
}

#[test]
fn launch_request_persists_familiar_id_on_the_session_row() -> anyhow::Result<()> {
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
        "familiarId": "sage"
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
        runtime.launches.borrow()[0].familiar_id.as_deref(),
        Some("sage")
    );

    // And it round-trips through the session list payload too.
    let list = handle_request("GET", "/sessions", temp_dir.path(), None)?;
    assert!(
        list.body.contains(r#""familiar_id":"sage""#),
        "list response should expose familiar_id, got: {}",
        list.body
    );
    Ok(())
}

#[test]
fn launch_request_rejects_unknown_familiar_id_without_inserting_session() -> anyhow::Result<()> {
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
        "familiarId": "missing"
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
        response.body.contains("unknown_familiar"),
        "expected unknown familiar error, got: {}",
        response.body
    );
    assert!(
        runtime.launches.borrow().is_empty(),
        "unknown familiar must not launch a runtime"
    );
    let list = handle_request("GET", "/sessions", temp_dir.path(), None)?;
    assert!(
        list.body == "[]",
        "unknown familiar must not insert a session row, got: {}",
        list.body
    );
    Ok(())
}

#[test]
fn launch_request_reports_familiar_config_errors_without_launching() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(temp_dir.path().join("familiars.toml"), "[[familiar]\n")?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "harness": "claude",
        "launchMode": "nonInteractive",
        "prompt": "hi",
        "familiarId": "sage"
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
    assert!(
        response.body.contains("familiar_lookup_failed"),
        "expected familiar config error, got: {}",
        response.body
    );
    assert!(
        runtime.launches.borrow().is_empty(),
        "malformed familiar config must not launch a runtime"
    );
    Ok(())
}

#[test]
fn root_binding_with_only_caller_familiar_id_present_is_invalid() -> anyhow::Result<()> {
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
        "callerFamiliarId": "cody",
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

    assert_binding_error(
        &response,
        400,
        "execution_binding_invalid",
        &["executionBinding.parent"],
    )?;
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

/// Regressions (#728 Task 3, §3.1): a present `callerFamiliarId` must
/// never be trimmed/collapsed into "absent". Each of these is a raw
/// presence/syntax failure and must report `execution_binding_invalid`
/// at `callerFamiliarId` — including for an otherwise-valid **root**
/// binding, where the old trim-then-filter-empty normalization silently
/// collapsed a present-but-blank value into "absent" and let the root
/// binding through as if `callerFamiliarId` had never been supplied.
#[test]
fn root_binding_with_null_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": null,
        "executionBinding": root_binding("sage"),
    })
    .to_string();
    let runtime = RecordingRuntime::default();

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
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn root_binding_with_non_string_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": 42,
        "executionBinding": root_binding("sage"),
    })
    .to_string();
    let runtime = RecordingRuntime::default();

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
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn root_binding_with_empty_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "",
        "executionBinding": root_binding("sage"),
    })
    .to_string();
    let runtime = RecordingRuntime::default();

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
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn root_binding_with_whitespace_caller_familiar_id_is_invalid() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    seed_familiars_toml(temp_dir.path())?;
    let project_root = temp_dir.path().join("repo");
    std::fs::create_dir_all(&project_root)?;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "prompt": "hello coven",
        "familiarId": "sage",
        "callerFamiliarId": "   ",
        "executionBinding": root_binding("sage"),
    })
    .to_string();
    let runtime = RecordingRuntime::default();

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
    assert_no_row_and_no_launch(temp_dir.path(), &runtime)?;
    Ok(())
}

#[test]
fn launch_request_rejects_cwd_outside_project_root() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("repo");
    let outside = temp_dir.path().join("outside");
    std::fs::create_dir_all(&project_root)?;
    std::fs::create_dir_all(&outside)?;
    let runtime = RecordingRuntime::default();
    let body = json!({
        "projectRoot": project_root,
        "cwd": outside,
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

    assert_eq!(response.status, 400);
    assert!(
        response.body.contains("outside the Coven project root"),
        "unexpected body: {}",
        response.body
    );
    assert!(runtime.launches.borrow().is_empty());
    Ok(())
}

#[test]
fn get_overview_counts_familiars_skills_and_research_from_local_sources() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();

    std::fs::write(
        home.join("familiars.toml"),
        r#"
[[familiar]]
id = "charm"
display_name = "Charm"
role = "steward"
description = "keeps the hearth"

[[familiar]]
id = "sage"
display_name = "Sage"
role = "researcher"
description = "digs deep"
"#,
    )?;

    for skill in ["eval-loop", "stream-scribe"] {
        let dir = home.join("skills").join(skill);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("metadata.json"),
            format!(r#"{{"name":"{skill}","description":"a skill","version":"1.0.0"}}"#),
        )?;
    }

    let research_dir = home.join("research");
    std::fs::create_dir_all(&research_dir)?;
    std::fs::write(
        research_dir.join("results.tsv"),
        "1\tharness capabilities\t7.5\t1.5\tcontinue\tnotes.md\n\
         2\tstream continuity\t9.0\t2.0\tadopt\tnotes.md\n",
    )?;

    let conn = store::open_store(&store_path(home))?;
    let now = "2026-01-01T00:00:00Z";
    for (id, status, familiar) in [
        ("s1", "running", Some("charm")),
        ("s2", "running", Some("charm")),
        ("s3", "running", Some("ghost-not-in-roster")),
        ("s4", "ended", Some("sage")),
    ] {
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
                familiar_id: familiar.map(str::to_string),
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
    assert_eq!(body["open_sessions"], 3);
    assert_eq!(body["total_familiars"], 2);
    // Only roster familiars with an open session count as active: charm
    // (running twice, deduped); sage's session ended; the ghost id is not
    // in the roster.
    assert_eq!(body["active_familiars"], 1);
    assert_eq!(body["skills_count"], 2);
    // Skill scores are stubbed at 0.0 until scoring lands.
    assert_eq!(body["average_skill_score"], 0);
    assert_eq!(body["research_iterations"], 2);
    assert_eq!(body["last_research_delta"], 2);
    Ok(())
}

// #1800: one entry without `description` used to answer 500 for the
// whole roster.
#[test]
fn familiars_route_serves_an_entry_without_description() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    std::fs::write(
        home.join("familiars.toml"),
        r#"[[familiar]]
id = "sage"
display_name = "Sage"
role = "Research"

[[familiar]]
id = "cody"
display_name = "Cody"
role = "Code"
description = "Builds and debugs."
"#,
    )?;
    let response = handle_request("GET", "/api/v1/familiars", home, None)?;
    assert_eq!(response.status, 200, "{}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body[0]["id"], "sage");
    assert_eq!(body[0]["description"], "");
    assert_eq!(body[1]["description"], "Builds and debugs.");
    Ok(())
}

#[test]
fn memory_overview_route_reports_capabilities_and_opaque_list_ids() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    std::fs::write(sage.join("notes.md"), "Durable fact.")?;

    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    assert_eq!(list.status, 200);
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    assert!(Uuid::parse_str(id).is_ok());
    assert_eq!(entries[0]["path"], "sage/notes.md");
    assert_eq!(entries[0]["verification_state"], "unknown");
    assert!(!list.body.contains(home.to_string_lossy().as_ref()));

    let response = handle_request("GET", "/api/v1/memory/overview", home, None)?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["totals"]["entries"], 1);
    assert_eq!(body["capabilities"]["detail"], true);
    assert_eq!(body["capabilities"]["verification"], false);
    assert_eq!(body["verification"]["state"], "unavailable");
    Ok(())
}

#[test]
fn memory_list_route_serializes_authoritative_source_without_absolute_path() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    std::fs::write(sage.join("notes.md"), "Durable fact.")?;

    let response = handle_request("GET", "/api/v1/memory", home, None)?;

    assert_eq!(response.status, 200);
    let entries: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        entries[0]["source"],
        serde_json::json!({
            "kind": "coven-origin",
            "label": "Coven origin"
        })
    );
    assert!(!response.body.contains(home.to_string_lossy().as_ref()));
    Ok(())
}

#[test]
fn memory_list_and_detail_routes_share_exact_source_metadata() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    std::fs::write(sage.join("notes.md"), "Durable fact.")?;

    let list_response = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list_response.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    let list_source = entries[0]["source"].clone();

    let detail_response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;
    let detail: serde_json::Value = serde_json::from_str(&detail_response.body)?;

    assert_eq!(detail_response.status, 200);
    assert_eq!(detail["source"], list_source);
    assert!(detail.get("path").is_none());
    assert!(!detail_response
        .body
        .contains(home.to_string_lossy().as_ref()));
    Ok(())
}

#[test]
fn memory_detail_route_returns_content_and_rejects_invalid_ids() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    std::fs::write(sage.join("notes.md"), "Durable fact.")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");

    let found = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;
    assert_eq!(found.status, 200);
    let body: serde_json::Value = serde_json::from_str(&found.body)?;
    assert_eq!(body["content"], "Durable fact.");
    assert!(body.get("path").is_none());
    assert!(!found.body.contains(home.to_string_lossy().as_ref()));

    let missing = handle_request(
        "GET",
        "/api/v1/memory/00000000-0000-0000-0000-000000000000",
        home,
        None,
    )?;
    assert_eq!(missing.status, 404);
    let missing_body: serde_json::Value = serde_json::from_str(&missing.body)?;
    assert_eq!(missing_body["error"]["code"], "memory_not_found");

    for path in [
        "/api/v1/memory/not-a-uuid",
        "/api/v1/memory/a/b",
        "/api/v1/memory/",
    ] {
        let invalid = handle_request("GET", path, home, None)?;
        assert_eq!(invalid.status, 400, "path {path}");
        let invalid_body: serde_json::Value = serde_json::from_str(&invalid.body)?;
        assert_eq!(invalid_body["error"]["code"], "invalid_request");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn memory_detail_route_sanitizes_unclassified_root_errors() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let outside_memory = outside.path().join("private-memory");
    std::fs::create_dir(&outside_memory)?;
    symlink(&outside_memory, temp.path().join("memory"))?;
    let id = "00000000-0000-0000-0000-000000000000";

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), temp.path(), None)?;

    assert_eq!(response.status, 503);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_content_unavailable");
    assert_eq!(
        body["error"]["message"],
        "Memory entry content is temporarily unavailable."
    );
    assert_eq!(
        body["error"]["details"],
        serde_json::json!({ "memoryId": id })
    );
    assert!(!response
        .body
        .contains(temp.path().to_string_lossy().as_ref()));
    assert!(!response
        .body
        .contains(outside.path().to_string_lossy().as_ref()));
    assert!(!response.body.contains("symlink"));
    Ok(())
}

#[test]
fn memory_detail_route_rejects_content_that_grows_over_the_limit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    let path = sage.join("notes.md");
    std::fs::write(&path, "small")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    std::fs::write(
        &path,
        vec![b'x'; crate::cockpit_sources::MEMORY_CONTENT_MAX_BYTES as usize + 1],
    )?;

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;

    assert_eq!(response.status, 413);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_content_too_large");
    assert_eq!(
        body["error"]["details"]["maxBytes"],
        crate::cockpit_sources::MEMORY_CONTENT_MAX_BYTES
    );
    Ok(())
}

#[test]
fn memory_detail_route_rejects_non_utf8_content() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    let path = sage.join("notes.md");
    std::fs::write(&path, "valid")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    std::fs::write(&path, [0xff, 0xfe])?;

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;

    assert_eq!(response.status, 422);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_content_invalid");
    Ok(())
}

#[test]
fn memory_detail_route_returns_path_safe_not_found_after_removal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    let path = sage.join("notes.md");
    std::fs::write(&path, "valid")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    std::fs::remove_file(&path)?;

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;

    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_not_found");
    assert_eq!(
        body["error"]["details"],
        serde_json::json!({ "memoryId": id })
    );
    assert!(!response.body.contains(home.to_string_lossy().as_ref()));
    assert!(!response.body.contains("sage/notes.md"));
    Ok(())
}

#[test]
fn memory_detail_route_returns_path_safe_not_found_for_non_regular_replacement() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    let path = sage.join("notes.md");
    std::fs::write(&path, "valid")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    std::fs::remove_file(&path)?;
    std::fs::create_dir(&path)?;

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;

    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_not_found");
    assert_eq!(
        body["error"]["details"],
        serde_json::json!({ "memoryId": id })
    );
    assert!(!response.body.contains(home.to_string_lossy().as_ref()));
    assert!(!response.body.contains("sage/notes.md"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn memory_detail_route_returns_path_safe_unavailable_after_permission_denial() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    struct PermissionRestore {
        path: std::path::PathBuf,
        permissions: Option<std::fs::Permissions>,
    }

    impl PermissionRestore {
        fn restore(mut self) -> std::io::Result<()> {
            let permissions = self.permissions.as_ref().expect("permissions").clone();
            std::fs::set_permissions(&self.path, permissions)?;
            self.permissions = None;
            Ok(())
        }
    }

    impl Drop for PermissionRestore {
        fn drop(&mut self) {
            if let Some(permissions) = self.permissions.take() {
                let _ = std::fs::set_permissions(&self.path, permissions);
            }
        }
    }

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let sage = home.join("memory").join("sage");
    std::fs::create_dir_all(&sage)?;
    let path = sage.join("notes.md");
    std::fs::write(&path, "valid")?;
    let list = handle_request("GET", "/api/v1/memory", home, None)?;
    let entries: serde_json::Value = serde_json::from_str(&list.body)?;
    let id = entries[0]["id"].as_str().expect("opaque id");
    let restore = PermissionRestore {
        path: path.clone(),
        permissions: Some(std::fs::metadata(&path)?.permissions()),
    };
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;

    let response = handle_request("GET", &format!("/api/v1/memory/{id}"), home, None)?;
    restore.restore()?;

    assert_eq!(response.status, 503);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "memory_content_unavailable");
    assert_eq!(
        body["error"]["details"],
        serde_json::json!({ "memoryId": id })
    );
    assert!(!response.body.contains(home.to_string_lossy().as_ref()));
    assert!(!response.body.contains("sage/notes.md"));
    Ok(())
}

#[test]
fn familiar_ward_route_reports_declared_surface() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let workspace = home.join("familiars").join("sage");
    std::fs::create_dir_all(&workspace)?;
    std::fs::write(
        workspace.join("ward.toml"),
        r#"principal_key_fingerprint = "SHA256:principal-key"
protected_surface = ["SOUL.md"]
default_tier = 2

[editable]
harness_blocks = ["tool_defaults"]

[approval_tiers.familiar_review]
blocks = ["tool_defaults"]
gate = "familiar_coherence_check"
human_veto_window_hours = 1
min_visible_seconds = 900

[[surface]]
path = "SOUL.md"
tier = 0

[[surface]]
path = "TOOLS.md"
tier = 1

[[probe]]
surface = "TOOLS.md"
id = "size-delta"
"#,
    )?;

    let response = handle_request("GET", "/api/v1/familiars/sage/ward", home, None)?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["familiarId"], "sage");
    assert_eq!(
        body["ward"]["principalKeyFingerprint"],
        "SHA256:principal-key"
    );
    assert_eq!(body["ward"]["defaultTier"], 2);
    assert_eq!(body["ward"]["surface"][0]["path"], "SOUL.md");
    assert_eq!(body["ward"]["surface"][0]["tier"], 0);
    assert_eq!(body["ward"]["surface"][1]["path"], "TOOLS.md");
    assert_eq!(body["ward"]["surface"][1]["tier"], 1);
    assert_eq!(body["ward"]["protectedSurface"][0], "SOUL.md");
    assert_eq!(
        body["ward"]["editable"]["harness_blocks"][0],
        "tool_defaults"
    );
    assert_eq!(
        body["ward"]["approvalTiers"]["familiar_review"]["gate"],
        "familiar_coherence_check"
    );
    assert_eq!(
        body["ward"]["approvalTiers"]["familiar_review"]["min_visible_seconds"],
        900
    );
    assert_eq!(body["ward"]["probes"][0]["surface"], "TOOLS.md");
    assert_eq!(body["ward"]["probes"][0]["id"], "size-delta");
    Ok(())
}

#[test]
fn familiar_ward_route_fails_closed_on_unknown_and_unconfigured() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;

    // Unknown familiar id.
    let response = handle_request("GET", "/api/v1/familiars/ghost/ward", home, None)?;
    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "familiar_not_found");

    // Known familiar without a ward.toml.
    let response = handle_request("GET", "/api/v1/familiars/sage/ward", home, None)?;
    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_not_configured");

    // Malformed ids are a 400, matching the /icon and /edits contract.
    for path in ["/api/v1/familiars//ward", "/api/v1/familiars/a/b/ward"] {
        let response = handle_request("GET", path, home, None)?;
        assert_eq!(response.status, 400, "path {path}");
        let body: serde_json::Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "invalid_request");
    }
    Ok(())
}

#[test]
fn put_familiar_icon_updates_existing_value() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response = handle_request_with_body(
        "PUT",
        "/api/v1/familiars/sage/icon",
        home,
        None,
        Some(r#"{"icon":"🌿"}"#),
    )?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["action"], "updated");
    assert_eq!(body["id"], "sage");
    let raw = std::fs::read_to_string(home.join("familiars.toml"))?;
    assert!(raw.contains("icon = \"🌿\""), "got {raw}");
    Ok(())
}

#[test]
fn put_familiar_icon_inserts_when_absent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response = handle_request_with_body(
        "PUT",
        "/api/v1/familiars/cody/icon",
        home,
        None,
        Some(r#"{"icon":"ph:lightning-fill"}"#),
    )?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["action"], "updated");
    let raw = std::fs::read_to_string(home.join("familiars.toml"))?;
    assert!(raw.contains("icon = \"ph:lightning-fill\""), "got {raw}");
    // Other familiar's icon must be untouched.
    assert!(raw.contains("icon = \"ph:leaf-fill\""));
    Ok(())
}

#[test]
fn put_familiar_icon_clears_when_null() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response = handle_request_with_body(
        "PUT",
        "/api/v1/familiars/sage/icon",
        home,
        None,
        Some(r#"{"icon":null}"#),
    )?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["action"], "cleared");
    let raw = std::fs::read_to_string(home.join("familiars.toml"))?;
    assert!(!raw.contains("ph:leaf-fill"));
    Ok(())
}

#[test]
fn put_familiar_icon_returns_404_for_unknown_id() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response = handle_request_with_body(
        "PUT",
        "/api/v1/familiars/ghost/icon",
        home,
        None,
        Some(r#"{"icon":"ph:ghost-fill"}"#),
    )?;
    assert_eq!(response.status, 404);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "familiar_not_found");
    Ok(())
}

#[test]
fn put_familiar_icon_rejects_non_string_icon() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response = handle_request_with_body(
        "PUT",
        "/api/v1/familiars/sage/icon",
        home,
        None,
        Some(r#"{"icon":[1,2,3]}"#),
    )?;
    assert_eq!(response.status, 400);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_request");
    // File must be untouched.
    let raw = std::fs::read_to_string(home.join("familiars.toml"))?;
    assert!(raw.contains("ph:leaf-fill"));
    Ok(())
}

#[test]
fn put_familiar_icon_with_empty_body_clears() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let response =
        handle_request_with_body("PUT", "/api/v1/familiars/sage/icon", home, None, None)?;
    assert_eq!(response.status, 200);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["action"], "cleared");
    Ok(())
}

#[test]
fn post_familiar_edits_applies_and_audits_tier2_write() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"hello ward"}]}"#,
    )?;

    assert_eq!(response.status, 200, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["disposition"], "applied");
    assert_eq!(body["changes"][0]["tier"], 2);
    assert_eq!(body["changes"][0]["disposition"], "applied");
    // Gate 4: a tier-2 write must carry a tamper-evident audit record.
    assert!(
        body["changes"][0]["audit"]["nextSha256"].is_string(),
        "expected audit record, got {}",
        body["changes"][0]
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes/today.md"))?,
        "hello ward"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_returns_413_and_writes_nothing_for_oversized_before_image() -> Result<()> {
    const EXPECTED_DIRECT_BATCH_RETAINED_BYTES_MAX: u64 = 16 * 1024 * 1024;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("scratch"))?;
    let oversized = workspace.join("scratch/large.bin");
    std::fs::File::create(&oversized)?.set_len(EXPECTED_DIRECT_BATCH_RETAINED_BYTES_MAX + 1)?;

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"notes/earlier.txt","contents":"must not commit"},
            {"target":"scratch/large.bin","contents":"replacement"}
        ]}"#,
    )?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_too_large");
    assert_eq!(
        body["error"]["details"]["limit"],
        "existingBeforeImageBytes"
    );
    assert_eq!(
        body["error"]["details"]["maxBytes"],
        EXPECTED_DIRECT_BATCH_RETAINED_BYTES_MAX
    );
    assert_eq!(body["error"]["details"]["target"], "scratch/large.bin");
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert!(!workspace.join("notes/earlier.txt").exists());
    assert_eq!(
        std::fs::metadata(&oversized)?.len(),
        EXPECTED_DIRECT_BATCH_RETAINED_BYTES_MAX + 1
    );
    assert!(
        std::fs::read_dir(workspace.join("scratch"))?.all(|entry| {
            !entry
                .map(|entry| entry.file_name().to_string_lossy().contains(".ward-"))
                .unwrap_or(false)
        }),
        "limit rejection must not leave staging artifacts"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 0);
    Ok(())
}

#[test]
fn post_familiar_edits_returns_413_and_writes_nothing_above_direct_edit_count_limit() -> Result<()>
{
    const EXPECTED_DIRECT_BATCH_EDIT_COUNT_MAX: usize = 32;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    let existing = workspace.join("notes/existing.txt");
    std::fs::write(&existing, "before")?;
    let mut edits = vec![json!({
        "target": "notes/existing.txt",
        "contents": "must not commit",
    })];
    edits.extend((1..=EXPECTED_DIRECT_BATCH_EDIT_COUNT_MAX).map(|index| {
        json!({
            "target": format!("batch/edit-{index}.txt"),
            "contents": "",
        })
    }));

    let response = post_edits(home, &json!({ "edits": edits }).to_string())?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_too_large");
    assert_eq!(body["error"]["details"]["limit"], "directBatchEdits");
    assert_eq!(
        body["error"]["details"]["attemptedEdits"],
        EXPECTED_DIRECT_BATCH_EDIT_COUNT_MAX + 1
    );
    assert_eq!(
        body["error"]["details"]["maxEdits"],
        EXPECTED_DIRECT_BATCH_EDIT_COUNT_MAX
    );
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert_eq!(std::fs::read_to_string(existing)?, "before");
    assert!(
        !workspace.join("batch").exists(),
        "count rejection must occur before preparing target parents"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 0);
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_huge_empty_list_before_gate2_or_staging() -> Result<()> {
    use std::fmt::Write as _;

    const HOSTILE_EDIT_COUNT: usize = 100_000;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    let mut request = String::with_capacity(crate::daemon::MAX_SOCKET_BODY_BYTES);
    request.push_str("{\"edits\":[");
    for index in 0..HOSTILE_EDIT_COUNT {
        if index != 0 {
            request.push(',');
        }
        write!(request, "{{\"target\":\"r/{index:x}\",\"contents\":\"\"}}")?;
    }
    request.push_str("]}");
    assert!(
        request.len() <= crate::daemon::MAX_SOCKET_BODY_BYTES,
        "regression fixture must fit under the framework body cap"
    );
    ward::reset_evaluate_call_count();

    let response = post_edits(home, &request)?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_too_large");
    assert_eq!(body["error"]["details"]["limit"], "directBatchEdits");
    assert_eq!(
        body["error"]["details"]["attemptedEdits"],
        HOSTILE_EDIT_COUNT
    );
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert_eq!(
        ward::evaluate_call_count(),
        0,
        "the shared edit budget must run before Ward Gate 2"
    );
    assert!(
        !home.join("pending").exists(),
        "oversized requests must not stage a proposal"
    );
    assert!(
        !home.join("coven.sqlite3").exists(),
        "oversized requests must not open the gate or audit store"
    );
    assert!(!workspace.join("r").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_accepts_exact_shared_count_with_one_tier1_edit() -> Result<()> {
    const EXPECTED_WARD_EDIT_COUNT_MAX: usize = 32;

    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    let mut edits = vec![json!({
        "target": "reviewed/skill.md",
        "contents": "held",
    })];
    edits.extend((0..EXPECTED_WARD_EDIT_COUNT_MAX - 1).map(|index| {
        json!({
            "target": format!("notes/lower-{index}.md"),
            "contents": "",
        })
    }));

    let response = post_edits(home, &json!({ "edits": edits }).to_string())?;

    assert_eq!(response.status, 202, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["disposition"], "staged");
    assert_eq!(body["reviewKind"], "coherence");
    let pending_path = PathBuf::from(body["pendingPath"].as_str().context("pendingPath")?);
    let pending: coven_threads_core::PendingProposal =
        serde_json::from_slice(&std::fs::read(pending_path)?)?;
    assert_eq!(pending.edits.len(), EXPECTED_WARD_EDIT_COUNT_MAX);
    assert!(
        !workspace.join("notes").exists(),
        "held mixed-tier requests must not apply lower-tier edits"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_one_tier1_plus_32_or_33_lower_tier_edits() -> Result<()> {
    const EXPECTED_WARD_EDIT_COUNT_MAX: usize = 32;

    for lower_tier_edits in [32, 33] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let workspace = seed_warded_familiar(home)?;
        let mut edits = vec![json!({
            "target": "reviewed/skill.md",
            "contents": "held",
        })];
        edits.extend((0..lower_tier_edits).map(|index| {
            json!({
                "target": format!("notes/lower-{index}.md"),
                "contents": "",
            })
        }));

        let response = post_edits(home, &json!({ "edits": edits }).to_string())?;

        assert_eq!(response.status, 413, "got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "ward_apply_too_large");
        assert_eq!(body["error"]["details"]["limit"], "directBatchEdits");
        assert_eq!(
            body["error"]["details"]["attemptedEdits"],
            lower_tier_edits + 1
        );
        assert_eq!(
            body["error"]["details"]["maxEdits"],
            EXPECTED_WARD_EDIT_COUNT_MAX
        );
        assert_eq!(body["error"]["details"]["writeApplied"], false);
        assert!(!home.join("pending").exists());
        assert!(!workspace.join("notes").exists());
    }
    Ok(())
}

#[test]
fn post_familiar_edits_rolls_back_tier2_write_after_later_commit_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    std::fs::create_dir_all(workspace.join("scratch"))?;
    std::fs::write(workspace.join("notes/today.md"), "before")?;
    let workspace = workspace.canonicalize()?;
    let blocked = workspace.join("scratch/blocked.txt");
    // This hook runs only when the commit loop reaches the second target,
    // after the first Tier 2 exchange has completed.
    ward::set_conditional_write_hook(blocked.clone(), b"concurrent create".to_vec());

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"notes/today.md","contents":"after"},
            {"target":"scratch/blocked.txt","contents":"free"}
        ]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_failed");
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert!(body.get("changes").is_none());
    assert_eq!(
        std::fs::read_to_string(workspace.join("notes/today.md"))?,
        "before"
    );
    assert_eq!(std::fs::read_to_string(blocked)?, "concurrent create");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 0);
    Ok(())
}

#[test]
fn post_familiar_edits_persists_audit_before_reporting_cleanup_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    let target = workspace.canonicalize()?.join("notes/today.md");
    std::fs::write(&target, "before")?;
    ward::set_direct_cleanup_failure(target.clone());

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_cleanup_failed");
    assert_eq!(body["error"]["details"]["writeApplied"], true);
    assert_eq!(body["error"]["details"]["retrySafe"], false);
    assert!(body["changes"][0]["audit"]["prevSha256"].is_string());
    assert_eq!(std::fs::read_to_string(target)?, "after");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 1);
    Ok(())
}

#[test]
fn post_familiar_edits_reports_applied_changes_when_audit_store_verification_fails() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    let target = workspace.canonicalize()?.join("notes/today.md");
    std::fs::write(&target, "before")?;
    set_direct_audit_store_failure(home.join("coven.sqlite3"));

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "audit_persist_failed");
    assert_eq!(body["error"]["details"]["writeApplied"], true);
    assert_eq!(body["error"]["details"]["retrySafe"], false);
    assert_eq!(body["changes"][0]["disposition"], "applied");
    assert_eq!(body["changes"][0]["audit"]["target"], "notes/today.md");
    assert_eq!(body["changes"][0]["audit"]["resolved"], "notes/today.md");
    assert_eq!(body["changes"][0]["audit"]["tier"], 2);
    assert!(body["changes"][0]["audit"]["prevSha256"].is_string());
    assert_eq!(
        body["changes"][0]["audit"]["nextSha256"]
            .as_str()
            .map(str::len),
        Some(64)
    );
    assert_eq!(body["changes"][0]["audit"]["bytesWritten"], 5);
    assert_eq!(std::fs::read_to_string(target)?, "after");
    Ok(())
}

#[test]
fn post_familiar_edits_serializes_commit_through_audit_persistence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().to_path_buf();
    let workspace = seed_warded_familiar(&home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    let target = workspace.join("notes/today.md");
    std::fs::write(&target, "before")?;
    let pause = set_direct_apply_pause(&home, "sage");

    let first_home = home.clone();
    let first = TestWorker::spawn(
        "first direct apply worker",
        pause.traced(move || {
            post_edits(
                &first_home,
                r#"{"edits":[{"target":"notes/today.md","contents":"first"}]}"#,
            )
        }),
    );
    pause.wait_until_reached("first direct apply to reach the pre-audit pause");

    let lock_probe = set_direct_apply_lock_probe(&home, "sage");
    let second_home = home.clone();
    let second = TestWorker::spawn("second direct apply worker", move || {
        post_edits(
            &second_home,
            r#"{"edits":[{"target":"notes/today.md","contents":"second"}]}"#,
        )
    });
    let lock_was_held = recv_test_signal(lock_probe, "second direct apply lock probe to complete")?;
    pause.release();

    let first_response = first.wait()??;
    let second_response = second.wait()??;

    assert!(
        lock_was_held,
        "direct apply lock was released before the first audit persisted"
    );
    assert_eq!(first_response.status, 200, "{}", first_response.body);
    assert_eq!(second_response.status, 200, "{}", second_response.body);
    assert_eq!(std::fs::read_to_string(target)?, "second");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 2);
    Ok(())
}

#[test]
fn post_familiar_edits_marks_unproven_rollback_as_ambiguous() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    std::fs::create_dir_all(workspace.join("scratch"))?;
    let workspace = workspace.canonicalize()?;
    let logged = workspace.join("notes/today.md");
    let free = workspace.join("scratch/output.txt");
    std::fs::write(&logged, "before")?;
    ward::set_conditional_write_hook(free.clone(), b"concurrent create".to_vec());
    ward::set_conditional_rollback_sabotage(free.clone(), logged.clone());

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"notes/today.md","contents":"after"},
            {"target":"scratch/output.txt","contents":"free"}
        ]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_ambiguous");
    assert!(body["error"]["details"]["writeApplied"].is_null());
    assert_eq!(body["error"]["details"]["retrySafe"], false);
    assert_eq!(
        body["error"]["details"]["targets"],
        serde_json::json!(["notes/today.md"])
    );
    assert_eq!(std::fs::read_to_string(logged)?, "after");
    assert_eq!(std::fs::read_to_string(free)?, "concurrent create");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 0);
    Ok(())
}

#[test]
fn post_familiar_edits_distinguishes_rollback_cleanup_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    std::fs::create_dir_all(workspace.join("scratch"))?;
    let workspace = workspace.canonicalize()?;
    let logged = workspace.join("notes/today.md");
    let free = workspace.join("scratch/output.txt");
    std::fs::write(&logged, "before")?;
    ward::set_conditional_write_hook(free.clone(), b"concurrent create".to_vec());
    ward::set_direct_cleanup_failure(logged.clone());

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"notes/today.md","contents":"after"},
            {"target":"scratch/output.txt","contents":"free"}
        ]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_rollback_cleanup_failed");
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert_eq!(body["error"]["details"]["retrySafe"], false);
    assert_eq!(body["error"]["details"]["targets"][0], "notes/today.md");
    assert_eq!(std::fs::read_to_string(logged)?, "before");
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let apply_audits: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_audits, 0);
    Ok(())
}

#[test]
fn post_familiar_edits_distinguishes_staging_cleanup_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    std::fs::create_dir_all(workspace.join("notes"))?;
    let target = workspace.canonicalize()?.join("notes/today.md");
    ward::set_staging_write_cleanup_failure(
        target.clone(),
        b"concurrent staging replacement".to_vec(),
    );

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"after"}]}"#,
    )?;

    assert_eq!(response.status, 500, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_rollback_cleanup_failed");
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert_eq!(body["error"]["details"]["retrySafe"], false);
    assert_eq!(
        body["error"]["details"]["targets"],
        serde_json::json!(["notes/today.md"])
    );
    assert!(!target.exists());
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_duplicate_resolved_targets() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"reviewed/skill.md","contents":"first"},
            {"target":"reviewed/../reviewed/skill.md","contents":"second"}
        ]}"#,
    )?;

    assert_eq!(response.status, 400, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["details"]["resolved"], "reviewed/skill.md");
    assert!(!home.join("pending").exists());

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"reviewed/skill.md","contents":"first"},
            {"target":"reviewed/SKILL.md","contents":"second"}
        ]}"#,
    )?;

    assert_eq!(response.status, 400, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(body["error"]["details"]["resolved"], "reviewed/SKILL.md");
    assert!(!home.join("pending").exists());

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"reviewed/caf\u00e9.md","contents":"first"},
            {"target":"reviewed/cafe\u0301.md","contents":"second"}
        ]}"#,
    )?;

    assert_eq!(response.status, 400, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_request");
    assert_eq!(
        body["error"]["details"]["resolved"],
        "reviewed/cafe\u{301}.md"
    );
    assert!(!home.join("pending").exists());

    let mut edits = vec![
        json!({"target": "reviewed/skill.md", "contents": "first"}),
        json!({
            "target": "reviewed/../reviewed/skill.md",
            "contents": "second",
        }),
    ];
    edits.extend((0..31).map(|index| {
        json!({
            "target": format!("notes/unique-{index}.md"),
            "contents": "",
        })
    }));
    let response = post_edits(home, &json!({ "edits": edits }).to_string())?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_too_large");
    assert_eq!(body["error"]["details"]["limit"], "directBatchEdits");
    assert_eq!(body["error"]["details"]["attemptedEdits"], 33);
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert!(
        !home.join("familiars/sage/notes").exists(),
        "the count budget must run before Gate-2 alias resolution"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_persists_apply_audit_rows_across_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    let first = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"hello ward"}]}"#,
    )?;
    assert_eq!(first.status, 200, "got {}", first.body);
    let first_body: Value = serde_json::from_str(&first.body)?;
    let first_next = first_body["changes"][0]["audit"]["nextSha256"]
        .as_str()
        .expect("apply response carries nextSha256")
        .to_string();

    // A fresh store connection stands in for a daemon restart: the rows
    // must come from disk, not the in-memory ApplyReport.
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let (tier, decision, diff_hash, detail, files_touched): (
        String,
        String,
        Vec<u8>,
        String,
        String,
    ) = conn.query_row(
        "SELECT tier, decision, diff_hash, detail, files_touched
         FROM ward_audit WHERE event_type = 'apply_audit' AND familiar_id = 'sage'",
        [],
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
    assert_eq!(tier, "tier_2");
    assert_eq!(decision, "applied");
    assert_eq!(hex_string(&diff_hash), first_next);
    let detail: Value = serde_json::from_str(&detail)?;
    assert!(detail["prev_sha256"].is_null(), "created file has no prev");
    assert_eq!(detail["bytes_written"], "hello ward".len() as u64);
    assert_eq!(
        serde_json::from_str::<Value>(&files_touched)?,
        serde_json::json!(["notes/today.md"])
    );

    // Overwrite: the second row's prev must chain to the first's next.
    let second = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"hello again"}]}"#,
    )?;
    assert_eq!(second.status, 200, "got {}", second.body);
    let second_detail: String = conn.query_row(
        "SELECT detail FROM ward_audit
         WHERE event_type = 'apply_audit' ORDER BY id DESC LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let second_detail: Value = serde_json::from_str(&second_detail)?;
    assert_eq!(second_detail["prev_sha256"], Value::String(first_next));

    // The ledger stays append-only under the new event type.
    let tampered = conn.execute(
        "UPDATE ward_audit SET decision = 'forged' WHERE event_type = 'apply_audit'",
        [],
    );
    assert!(
        tampered.is_err(),
        "append-only trigger must abort UPDATEs on apply_audit rows"
    );
    Ok(())
}

// ---- GET /api/v1/familiars/{id}/audit (ward_audit read surface) -------

#[test]
fn familiar_audit_route_serves_ledger_rows_newest_first() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    let response = handle_request("GET", "/api/v1/familiars/sage/audit", home, None)?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["ok"], true);
    assert_eq!(body["records"], serde_json::json!([]));

    post_edits(
        home,
        r#"{"edits":[{"target":"notes/a.md","contents":"one"}]}"#,
    )?;
    post_edits(
        home,
        r#"{"edits":[{"target":"notes/b.md","contents":"two"}]}"#,
    )?;

    let response = handle_request(
        "GET",
        "/api/v1/familiars/sage/audit?event=apply_audit",
        home,
        None,
    )?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    let records = body["records"].as_array().expect("records array");
    assert_eq!(records.len(), 2);
    // Newest first: the second write leads.
    assert_eq!(
        records[0]["filesTouched"],
        serde_json::json!(["notes/b.md"])
    );
    assert_eq!(records[0]["eventType"], "apply_audit");
    assert_eq!(records[0]["tier"], "tier_2");
    assert_eq!(records[0]["decision"], "applied");
    assert_eq!(records[0]["channel"], "mutation");
    assert!(records[0]["diffSha256"].is_string());
    assert_eq!(records[0]["detail"]["bytes_written"], 3);

    let limited = handle_request(
        "GET",
        "/api/v1/familiars/sage/audit?event=apply_audit&limit=1",
        home,
        None,
    )?;
    let body: Value = serde_json::from_str(&limited.body)?;
    assert_eq!(body["records"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[test]
fn familiar_audit_route_keeps_files_touched_an_array_for_malformed_legacy_json() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, familiar_id, ward_hash, decision, files_touched,
            submitted_at, decided_at
         ) VALUES ('apply_audit', 'sage', ?1, 'applied', ?2, ?3, ?3)",
        rusqlite::params![
            vec![0x11_u8; 32],
            "{malformed legacy json",
            "2026-07-26T00:00:00Z"
        ],
    )?;

    let response = handle_request("GET", "/api/v1/familiars/sage/audit", home, None)?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["records"][0]["filesTouched"], serde_json::json!([]));
    Ok(())
}

#[test]
fn familiar_audit_route_preserves_malformed_detail_as_detail_raw() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, familiar_id, ward_hash, decision, detail, files_touched,
            submitted_at, decided_at
         ) VALUES ('apply_audit', 'sage', ?1, 'applied', ?2, '[]', ?3, ?3)",
        rusqlite::params![
            vec![0x11_u8; 32],
            "{malformed detail",
            "2026-07-26T00:00:00Z"
        ],
    )?;

    let response = handle_request("GET", "/api/v1/familiars/sage/audit", home, None)?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert!(body["records"][0]["detail"].is_null());
    assert_eq!(body["records"][0]["detailRaw"], "{malformed detail");
    Ok(())
}

#[test]
fn familiar_audit_route_normalizes_numeric_legacy_tier() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    conn.execute(
        "INSERT INTO ward_audit (
            event_type, familiar_id, ward_hash, tier, decision, files_touched,
            submitted_at, decided_at
         ) VALUES ('proposal_submitted', 'sage', ?1, ?2, 'staged:coherence',
                   '[]', ?3, ?3)",
        rusqlite::params![vec![0x11_u8; 32], 1_i64, "2026-07-26T00:00:00Z"],
    )?;

    let response = handle_request("GET", "/api/v1/familiars/sage/audit", home, None)?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["records"][0]["tier"], "tier_1");
    Ok(())
}

#[test]
fn familiar_audit_route_fails_closed_on_unknown_and_bad_limit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    let response = handle_request("GET", "/api/v1/familiars/ghost/audit", home, None)?;
    assert_eq!(response.status, 404, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "familiar_not_found");

    for path in [
        "/api/v1/familiars/sage/audit?limit=0",
        "/api/v1/familiars/sage/audit?limit=1001",
        "/api/v1/familiars/sage/audit?limit=abc",
        "/api/v1/familiars/sage/audit?event=",
        "/api/v1/familiars/sage/audit?event=ApplyAudit",
        "/api/v1/familiars/sage/audit?event=apply%20audit",
        "/api/v1/familiars/sage/audit?event=unknown_tag",
    ] {
        let response = handle_request("GET", path, home, None)?;
        assert_eq!(response.status, 400, "path {path} got {}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["error"]["code"], "invalid_request");
    }
    Ok(())
}

#[test]
fn post_familiar_edits_refuses_traversal_and_writes_nothing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    // All-or-nothing: a clean tier-2 edit bundled with a traversal escape
    // must not be written either.
    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"notes/ok.md","contents":"fine"},
            {"target":"../escape.md","contents":"nope"}
        ]}"#,
    )?;

    assert_eq!(response.status, 403, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_refused");
    assert!(!workspace.join("notes/ok.md").exists());
    assert!(!home.join("familiars/escape.md").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_refuses_unsigned_protected_write() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    #[cfg(feature = "threads-test-clock")]
    let refusal_now =
        seed_deterministic_threads_clock(home, "fixture-cap", "2026-09-09T10:00:00Z")?;
    let workspace = seed_warded_familiar(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"SOUL.md","contents":"new identity"}]}"#,
    )?;

    assert_eq!(response.status, 403, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "protected_proposal_forbidden");
    assert_eq!(body["error"]["details"]["targets"][0], "SOUL.md");
    assert!(!response.body.contains("new identity"));
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        "# Sage\n"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let rejection_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE event_type = 'proposal_rejected'
           AND decision = 'protected-target-not-proposable'
           AND approver IS NULL AND detail IS NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(rejection_count, 1);
    #[cfg(feature = "threads-test-clock")]
    {
        let (submitted_at, decided_at): (String, String) = conn.query_row(
            "SELECT submitted_at, decided_at FROM ward_audit
             WHERE event_type = 'proposal_rejected'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let expected = refusal_now.format(&time::format_description::well_known::Rfc3339)?;
        assert_eq!(submitted_at, expected);
        assert_eq!(decided_at, expected);
    }
    let reservations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM coven_ward_audit_reservations",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        reservations, 0,
        "completed refusal must release its reservation"
    );
    assert!(!home.join("pending").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_client_fingerprint_for_protected_write() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"SOUL.md","contents":"new identity"}],
            "principalKeyFingerprint":"fpr-val"}"#,
    )?;

    assert_eq!(response.status, 403, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "protected_proposal_forbidden");
    assert_eq!(body["error"]["details"]["targets"][0], "SOUL.md");
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        "# Sage\n"
    );
    assert!(!home.join("pending").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_protected_refusal_fails_closed_when_audit_is_full() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    saturate_ward_audit_capacity(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"SOUL.md","contents":"forbidden replacement"}],
            "principalKeyFingerprint":"fpr-val"}"#,
    )?;

    assert_eq!(response.status, 507, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_audit_capacity_exceeded");
    assert_eq!(body["error"]["details"]["writeApplied"], false);
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        "# Sage\n"
    );
    assert!(!home.join("pending").exists());
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let terminal_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit
         WHERE event_type IN ('proposal_rejected', 'proposal_approved', 'proposal_vetoed')",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        terminal_count, 0,
        "audit exhaustion must not invent an outcome"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_cannot_demote_protection_through_ward_toml() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;
    let ward_path = workspace.join(ward::WARD_CONFIG_FILE);
    let before = std::fs::read_to_string(&ward_path)?;
    let replacement = before
        .replace(
            r#"protected_surface = ["SOUL.md"]"#,
            "protected_surface = []",
        )
        .replacen(
            "path = \"SOUL.md\"\ntier = 0",
            "path = \"SOUL.md\"\ntier = 2",
            1,
        );
    let request = json!({
        "edits": [{
            "target": ward::WARD_CONFIG_FILE,
            "contents": replacement,
        }],
        "principalKeyFingerprint": "fpr-val",
    })
    .to_string();

    let response = post_edits(home, &request)?;

    assert_eq!(response.status, 403, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "protected_proposal_forbidden");
    assert_eq!(
        body["error"]["details"]["targets"][0],
        ward::WARD_CONFIG_FILE
    );
    assert_eq!(std::fs::read_to_string(ward_path)?, before);
    assert!(!response.body.contains("principal_key_fingerprint"));
    Ok(())
}

#[test]
fn post_familiar_edits_never_stages_protected_drift() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    std::fs::write(workspace.join("SOUL.md"), "# Mallory\n")?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"SOUL.md","contents":"new identity v2"}],
            "principalKeyFingerprint":"fpr-val"}"#,
    )?;
    assert_eq!(response.status, 403, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "protected_proposal_forbidden");
    assert_eq!(
        std::fs::read_to_string(workspace.join("SOUL.md"))?,
        "# Mallory\n"
    );
    assert!(!home.join("pending").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_blocked_target_refuses_even_with_drifted_surface() -> Result<()> {
    // Review finding: a mixed proposal (drifted Tier-0 edit + traversal
    // escape) must be refused as a unit BEFORE the threads gate can stage
    // it — a blocked target must never ride into ~/.coven/pending/.
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    std::fs::write(workspace.join("SOUL.md"), "# Mallory\n")?;

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"SOUL.md","contents":"new identity v2"},
            {"target":"../escape.md","contents":"nope"}
        ], "principalKeyFingerprint":"fpr-val"}"#,
    )?;
    assert_eq!(response.status, 403, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "protected_proposal_forbidden");
    // Nothing was staged and nothing escaped.
    let pending = home.join("pending");
    let staged_count = std::fs::read_dir(&pending)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(staged_count, 0, "blocked proposal must not stage");
    assert!(!home.join("familiars/escape.md").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_editable_tier_bypasses_the_weave() -> Result<()> {
    // Editable-tier writes are the Ward tiers' lane: the weave reports no
    // verdicts and appends no validation rows to ward_audit. Gate 4
    // persistence (#414) still appends the applied write's audit record.
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;
    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"hello ward"}]}"#,
    )?;
    assert_eq!(response.status, 200, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(
        body["threadsGate"]["verdicts"].as_array().map(Vec::len),
        Some(0)
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let verdict_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'validation_verdict'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(verdict_count, 0, "weave must not adjudicate editable tiers");
    let apply_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'apply_audit'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(apply_count, 1, "applied tier-2 write must persist Gate 4");
    Ok(())
}

#[test]
fn coherence_before_image_must_match_the_reprobed_baseline() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, _, _) = stage_coherence_edit(home, "reviewed/skill.md", Some("before"), "after")?;
    let staged: Value = serde_json::from_slice(&std::fs::read(pending)?)?;
    let reports: Vec<crate::ward_probes::SurfaceProbeReport> =
        serde_json::from_value(staged["probes"].clone())?;
    let before_images = vec![ProposalBeforeImage {
        target: "reviewed/skill.md".to_string(),
        resolved: Some("reviewed/skill.md".to_string()),
        contents: Some(coven_threads_core::StagedContents::from_bytes(
            b"drift after re-probe",
        )),
    }];

    let error = verify_coherence_before_images_match_reports(&before_images, &reports)
        .expect_err("a post-probe baseline race must fail closed");

    assert!(
        error
            .to_string()
            .contains("changed after coherence re-probe"),
        "unexpected error: {error:#}"
    );
    Ok(())
}

#[cfg(not(feature = "threads-test-clock"))]
#[test]
fn ward_power_loss_fixture_route_is_unavailable_in_default_build() -> Result<()> {
    let temp = tempfile::tempdir()?;
    for authority in [RequestAuthority::OwnerLocalIpc, RequestAuthority::Tcp] {
        let response = handle_request_with_runtime_and_authority(
            "POST",
            "/api/v1/internal/ward/power-loss",
            temp.path(),
            None,
            Some(r#"{"capability":"fixture-cap","action":"freeze"}"#),
            &NoopSessionRuntime,
            authority,
        )?;
        assert_eq!(response.status, 404, "{authority:?}: {}", response.body);
    }
    assert!(
        !temp.path().join("test-fixtures").exists(),
        "a default build must not create fixture state"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_holds_tier1_write() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_warded_familiar(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"reviewed/skill.md","contents":"tweak"}]}"#,
    )?;

    // Gate 3 G3.1: a pure Tier-1 hold is staged for coherence review
    // instead of dead-ending as a bare hold. Nothing is written.
    assert_eq!(response.status, 202, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["disposition"], "staged");
    assert_eq!(body["reviewKind"], "coherence");
    assert_eq!(
        body["changes"][0]["verdict"]["kind"],
        "requiresCoherenceReview"
    );
    assert!(!workspace.join("reviewed/skill.md").exists());

    // The pending file exists, carries the sidecar marker, and still
    // parses as the core PendingProposal type (marker is additive).
    let pending_path =
        std::path::PathBuf::from(body["pendingPath"].as_str().expect("pendingPath present"));
    let raw = std::fs::read_to_string(&pending_path)?;
    let staged: serde_json::Value = serde_json::from_str(&raw)?;
    assert_eq!(staged["reviewKind"], "coherence");
    assert_eq!(staged["probes"][0]["surface"], "reviewed/skill.md");
    assert_eq!(staged["probes"][0]["status"], "passed");
    assert_eq!(staged["probes"][0]["results"].as_array().unwrap().len(), 2);
    let parsed: coven_threads_core::PendingProposal = serde_json::from_str(&raw)?;
    assert_eq!(parsed.id.0.to_string(), body["proposalId"]);
    assert_eq!(parsed.edits.len(), 1);

    // One proposal_submitted row landed in the append-only ledger.
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'proposal_submitted' \
         AND decision = 'staged:coherence'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 1);

    // Explicit approval re-probes and atomically applies the reviewed
    // surface, then consumes the staged proposal.
    let proposal_id = body["proposalId"].as_str().expect("proposalId");
    let approve = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some("{}"),
    )?;
    assert_eq!(approve.status, 200, "got {}", approve.body);
    let approve_body: Value = serde_json::from_str(&approve.body)?;
    assert_eq!(approve_body["decision"], "approved");
    assert_eq!(approve_body["reviewKind"], "coherence");
    assert_eq!(
        std::fs::read_to_string(workspace.join("reviewed/skill.md"))?,
        "tweak"
    );
    assert!(!pending_path.exists(), "approved proposal must be consumed");
    Ok(())
}

#[test]
fn post_familiar_edits_stages_scheduled_publication_from_retired_ward_intake() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"TOOLS.md","contents":"after tools\n"},
            {"target":"HEARTBEAT.md","contents":"after heartbeat\n"}
        ]}"#,
    )?;

    assert_eq!(response.status, 202, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["disposition"], "staged");
    assert!(body.get("reviewKind").is_none());
    assert_eq!(
        body["scheduledProposal"]["classification"]["approval_path"]["kind"],
        "familiar_coherence"
    );
    assert_eq!(
        body["scheduledProposal"]["lifecycle"]["state"],
        "veto_window_open"
    );
    assert_eq!(
        body["scheduledProposal"]["region_evidence"]
            .as_array()
            .map(|items| items.len()),
        Some(2)
    );

    let pending_path =
        std::path::PathBuf::from(body["pendingPath"].as_str().context("pending path")?);
    let raw = std::fs::read_to_string(&pending_path)?;
    let staged: Value = serde_json::from_str(&raw)?;
    assert_eq!(staged["schema"], "phase5_v1");
    assert!(staged.get("reviewKind").is_none());
    assert_eq!(
        staged["identityEvidence"].as_array().map(Vec::len),
        Some(32),
        "scheduled staging must preserve the active identity-policy binding"
    );
    assert_eq!(
        staged["classification"]["affected_regions"][0],
        "tool_defaults"
    );
    assert_eq!(
        staged["classification"]["affected_regions"][1],
        "heartbeat_behavior"
    );
    let document = ProposalEnvelopeDocument::parse_preflighted(raw.as_bytes())?;
    assert!(document.identity_evidence.is_some());
    let mut restored = parse_proposal_envelope(&document.authority_bytes()?)?;
    assert_eq!(document.identity_evidence, restored.identity_evidence);
    assert_eq!(document.revision()?, restored.revision()?);
    restored.identity_evidence = None;
    assert_ne!(document.revision()?, restored.revision()?);
    let scheduled = document
        .scheduled()
        .context("supported intake must stage a scheduled proposal")?;
    assert_eq!(scheduled.pending().edits.len(), 2);
    assert_eq!(scheduled.pending().edits[0].surface.as_str(), "TOOLS.md");
    assert_eq!(
        scheduled.pending().edits[1].surface.as_str(),
        "HEARTBEAT.md"
    );
    assert_eq!(
        scheduled.materialized_diff().surfaces()[0]
            .before
            .as_deref(),
        Some("before tools\n".as_bytes())
    );
    assert_eq!(
        scheduled.materialized_diff().surfaces()[1]
            .before
            .as_deref(),
        Some("before heartbeat\n".as_bytes())
    );

    let proposal_id = body["proposalId"].as_str().context("proposal id")?;
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let submitted_detail: String = conn.query_row(
        "SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_submitted'",
        [proposal_id],
        |row| row.get(0),
    )?;
    let submitted_detail: Value = serde_json::from_str(&submitted_detail)?;
    assert_eq!(submitted_detail["classification"], staged["classification"]);
    assert_eq!(submitted_detail["earliest_close"], staged["earliest_close"]);
    assert_eq!(submitted_detail["veto_deadline"], staged["veto_deadline"]);
    let premature = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/approve"),
        home,
        None,
        Some(&scheduled_decision_body(home, proposal_id, None)?),
    )?;
    assert_eq!(premature.status, 409, "got {}", premature.body);
    let premature_body: Value = serde_json::from_str(&premature.body)?;
    assert_eq!(premature_body["why"], "proposal-minimum-visibility-open");
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "before tools\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("HEARTBEAT.md"))?,
        "before heartbeat\n"
    );

    crate::threads_clock::with_test_time(
        home,
        time::OffsetDateTime::now_utc() + time::Duration::hours(2),
        || -> Result<()> {
            assert_eq!(process_due_threads_proposals(home)?, 1);
            Ok(())
        },
    )?;
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "after tools\n"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("HEARTBEAT.md"))?,
        "after heartbeat\n"
    );
    assert!(!pending_path.exists(), "replayed proposal must be consumed");
    Ok(())
}

#[test]
fn post_familiar_edits_scheduled_identity_drift_closes_window_without_writing() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;
    let response = post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
    )?;
    assert_eq!(response.status, 202, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    let proposal_id = body["proposalId"].as_str().context("proposal id")?;
    let pending = Path::new(body["pendingPath"].as_str().context("pending path")?);
    let document = read_pending_proposal_document(pending)?;
    std::fs::write(
        workspace.join("SOUL.md"),
        format!(
            "{}\nAn additional source revision.\n",
            valid_identity_soul()
        ),
    )?;
    let config = ward::WardConfig::load(&workspace)?.context("active config")?;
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
    crate::threads_clock::with_test_time(
        home,
        time::OffsetDateTime::now_utc() + time::Duration::hours(2),
        || -> Result<()> {
            assert_eq!(process_due_threads_proposals(home)?, 1);
            Ok(())
        },
    )?;
    assert!(!pending.exists());
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "before tools\n"
    );
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let detail: String = conn.query_row(
        "SELECT detail FROM ward_audit WHERE proposal_id = ?1 AND event_type = 'proposal_rejected'",
        [proposal_id],
        |row| row.get(0),
    )?;
    let close: coven_threads_core::ProposalWindowCloseAuditDetail = serde_json::from_str(&detail)?;
    assert_eq!(
        close.reason,
        coven_threads_core::WindowCloseReason::EvidenceDiverged
    );
    assert_eq!(process_due_threads_proposals(home)?, 0);
    let terminals: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id = ?1
         AND event_type IN ('proposal_approved', 'proposal_rejected', 'proposal_vetoed')",
        [proposal_id],
        |row| row.get(0),
    )?;
    assert_eq!(terminals, 1);
    Ok(())
}

#[test]
fn durable_manual_decision_survives_transient_ward_unavailability() -> Result<()> {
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
    let ward_path = home.join("familiars/sage/ward.toml");
    let ward = std::fs::read(&ward_path)?;
    std::fs::remove_file(&ward_path)?;

    assert_eq!(process_due_threads_proposals(home)?, 0);
    let staged: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    assert_eq!(staged["decisionRequest"]["decision"], "approve");
    assert!(!home.join("pending/quarantine").exists());
    let conn = store::open_store(&home.join("coven.sqlite3"))?;
    let reservations: i64 = conn.query_row(
        "SELECT COUNT(*) FROM coven_ward_audit_reservations
         WHERE token = ?1",
        [format!("proposal:{proposal_id}:approve")],
        |row| row.get(0),
    )?;
    assert_eq!(reservations, 1);
    drop(conn);

    std::fs::write(&ward_path, ward)?;
    assert_eq!(process_due_threads_proposals(home)?, 1);
    assert!(!pending.exists());
    Ok(())
}

#[test]
fn open_window_decision_survives_transient_ward_read_failure() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (pending, proposal_id) = stage_scheduled_reviewed_edit(
        home,
        coven_threads_core::ApprovalPath::FamiliarCoherence {
            veto: coven_threads_core::VetoWindow::new(
                std::time::Duration::from_secs(300),
                std::time::Duration::from_secs(60),
            ),
        },
        time::OffsetDateTime::now_utc() - time::Duration::minutes(2),
    )?;
    assert_eq!(process_due_threads_proposals(home)?, 0);
    let decision_body = scheduled_decision_body(home, &proposal_id, None)?;
    set_proposal_decision_failpoint(Some((
        ProposalDecisionFailpoint::ClaimBeforeValidation,
        proposal_id.clone(),
    )));
    let interrupted = handle_request_with_body(
        "POST",
        &format!("/api/v1/threads/proposals/{proposal_id}/reject"),
        home,
        None,
        Some(&decision_body),
    );
    interrupted.expect_err("failpoint must interrupt the rejection");
    let staged: Value = serde_json::from_slice(&std::fs::read(&pending)?)?;
    assert_eq!(staged["decisionRequest"]["decision"], "reject");
    let ward_path = home.join("familiars/sage/ward.toml");
    let backup = home.join("familiars/sage/ward.toml.backup");
    std::fs::rename(&ward_path, &backup)?;
    std::fs::create_dir(&ward_path)?;

    assert_eq!(process_due_threads_proposals(home)?, 0);
    let claim = find_pending_decision_claim(home, &proposal_id, "reject")
        .context("transient Ward failure retains the durable rejection claim")?;
    assert!(!pending.exists());
    assert!(!home.join("pending/quarantine").exists());

    std::fs::remove_dir(&ward_path)?;
    std::fs::rename(&backup, &ward_path)?;
    assert!(recover_proposal_claim(home, &claim)?);
    assert!(!claim.exists());
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_oversized_scheduled_before_image_before_staging() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, accepted_retired_ward())?;
    migrate_retired_ward(home)?;
    let oversized_before = 10 * 1024 * 1024_u64;
    std::fs::File::create(workspace.join("TOOLS.md"))?.set_len(oversized_before)?;
    std::fs::File::create(workspace.join("HEARTBEAT.md"))?.set_len(oversized_before)?;

    let response = post_edits(
        home,
        r#"{"edits":[
            {"target":"TOOLS.md","contents":"after tools\n"},
            {"target":"HEARTBEAT.md","contents":"after heartbeat\n"}
        ]}"#,
    )?;

    assert_eq!(response.status, 413, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_apply_too_large");
    assert_eq!(
        body["error"]["details"]["limit"],
        "directBatchRetainedBytes"
    );
    assert_eq!(
        body["error"]["details"]["maxBytes"],
        ward::WARD_RETAINED_CONTENT_MAX_BYTES
    );
    assert!(body["error"]["details"]["attemptedBytes"]
        .as_u64()
        .is_some_and(|bytes| bytes > ward::WARD_RETAINED_CONTENT_MAX_BYTES));
    let pending_entries = home
        .join("pending")
        .read_dir()
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(
        pending_entries, 0,
        "rejected staging must not publish a proposal"
    );
    assert_eq!(
        std::fs::metadata(workspace.join("TOOLS.md"))?.len(),
        oversized_before
    );
    assert_eq!(
        std::fs::metadata(workspace.join("HEARTBEAT.md"))?.len(),
        oversized_before
    );
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_unknown_scheduled_region_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, unknown_region_retired_ward())?;
    migrate_retired_ward(home)?;
    std::fs::create_dir_all(workspace.join("reviewed"))?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"reviewed/skill.md","contents":"tweak"}]}"#,
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "scheduled_publication_invalid");
    assert_eq!(
        body["error"]["details"]["why"],
        "proposal-region-evidence-missing"
    );
    assert!(!home.join("pending").exists());
    assert!(!workspace.join("reviewed/skill.md").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_inconsistent_scheduled_region_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, inconsistent_region_retired_ward())?;
    migrate_retired_ward(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"TOOLS.md","contents":"after tools\n"}]}"#,
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "scheduled_publication_invalid");
    assert_eq!(
        body["error"]["details"]["why"],
        "proposal-classification-invalid"
    );
    assert_eq!(
        body["error"]["details"]["reason"],
        "reviewed tier requires familiar review or a stronger approval path"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("TOOLS.md"))?,
        "before tools\n"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_protected_region_schedule() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let workspace = seed_retired_ward_familiar(home, protected_region_retired_ward())?;
    migrate_retired_ward(home)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"AGENTS.md","contents":"after agents\n"}]}"#,
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "scheduled_publication_invalid");
    assert_eq!(
        body["error"]["details"]["why"],
        "proposal-classification-invalid"
    );
    assert_eq!(
        body["error"]["details"]["reason"],
        "protected surfaces are not schedulable through ApprovalPath"
    );
    assert_eq!(
        std::fs::read_to_string(workspace.join("AGENTS.md"))?,
        "before agents\n"
    );
    Ok(())
}

#[test]
fn post_familiar_edits_fails_closed_without_ward_toml() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;
    let workspace = home.join("familiars").join("sage");
    std::fs::create_dir_all(&workspace)?;

    let response = post_edits(
        home,
        r#"{"edits":[{"target":"notes/today.md","contents":"hello"}]}"#,
    )?;

    assert_eq!(response.status, 409, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "ward_not_configured");
    assert!(!workspace.join("notes/today.md").exists());
    Ok(())
}

#[test]
fn post_familiar_edits_returns_404_for_unknown_familiar() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_familiars_toml(home)?;

    let response = handle_request_with_body(
        "POST",
        "/api/v1/familiars/ghost/edits",
        home,
        None,
        Some(r#"{"edits":[{"target":"x.md","contents":"y"}]}"#),
    )?;

    assert_eq!(response.status, 404, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "familiar_not_found");
    Ok(())
}

#[test]
fn post_familiar_edits_rejects_missing_edits_field() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    seed_warded_familiar(home)?;

    let response = post_edits(home, r#"{"nope":true}"#)?;

    assert_eq!(response.status, 400, "got {}", response.body);
    let body: serde_json::Value = serde_json::from_str(&response.body)?;
    assert_eq!(body["error"]["code"], "invalid_request");
    Ok(())
}
