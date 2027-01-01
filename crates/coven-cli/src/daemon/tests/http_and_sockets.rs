use super::*;

#[cfg(unix)]
#[test]
fn socket_path_overflow_matches_what_bind_accepts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let base = temp.path().canonicalize()?;
    let probe = home_with_socket_len(&base, 200).unwrap();
    let (_, limit) = socket_path_overflow(&probe).expect("200 bytes cannot fit");
    let at_limit = home_with_socket_len(&base, limit).expect("temp dir leaves headroom");
    let over_limit = home_with_socket_len(&base, limit + 1).unwrap();
    assert_eq!(socket_path_overflow(&at_limit), None);
    assert_eq!(socket_path_overflow(&over_limit), Some((limit + 1, limit)));

    // The limit is the kernel's: a socket binds at exactly the limit and
    // not one byte past it.
    for home in [&at_limit, &over_limit] {
        std::fs::create_dir(home)?;
    }
    let bound = UnixListener::bind(daemon_socket_path(&at_limit));
    assert!(bound.is_ok(), "{bound:?}");
    let refused = UnixListener::bind(daemon_socket_path(&over_limit));
    assert!(refused.is_err(), "bind accepted {} bytes", limit + 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn api_listener_wait_observes_pending_connections_without_consuming_them() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("wait.sock");
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    assert!(!wait_for_api_connection(&listener));
    let _client = UnixStream::connect(&path)?;
    assert!(wait_for_api_connection(&listener));
    listener.accept()?;
    assert!(!wait_for_api_connection(&listener));

    let tcp = std::net::TcpListener::bind("127.0.0.1:0")?;
    tcp.set_nonblocking(true)?;
    let _peer = std::net::TcpStream::connect(tcp.local_addr()?)?;
    assert!(wait_for_api_connection(&tcp));
    tcp.accept()?;
    assert!(!wait_for_api_connection(&tcp));
    Ok(())
}

#[test]
fn http_response_reader_times_out_when_peer_never_responds() {
    // This reader always WouldBlocks: the deadline is the only possible
    // exit. A wall-clock promptness assertion would also time scheduling.
    let error = read_http_response_with_deadline(&mut NeverReady, Duration::from_millis(30), 1024)
        .unwrap_err();

    assert!(error.to_string().contains("timed out"), "got: {error:#}");
}

#[test]
fn seeding_trust_preserves_existing_config() -> Result<()> {
    let home = tempfile::tempdir()?;
    let work = tempfile::tempdir()?;
    let config = home.path().join(".claude.json");
    std::fs::write(
        &config,
        serde_json::to_string(&serde_json::json!({
            "numStartups": 7,
            "projects": {
                "/some/other/repo": { "hasTrustDialogAccepted": true, "ignorePatterns": ["x"] }
            }
        }))?,
    )?;

    ensure_dir_trusted_in_config(&config, work.path().to_str().unwrap());

    let key = std::fs::canonicalize(work.path())?
        .to_string_lossy()
        .into_owned();
    let root: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&config)?)?;
    // Untouched siblings survive...
    assert_eq!(root["numStartups"], serde_json::json!(7));
    assert_eq!(
        root["projects"]["/some/other/repo"]["ignorePatterns"],
        serde_json::json!(["x"])
    );
    // ...and the new dir is now trusted.
    assert_eq!(
        root["projects"][&key]["hasTrustDialogAccepted"],
        serde_json::json!(true)
    );
    Ok(())
}

#[test]
fn live_runtime_replacement_drops_old_handle_after_registry_unlock() -> Result<()> {
    let runtime = LiveSessionRuntime::default();
    let dropped_after_unlock = Arc::new(AtomicBool::new(false));
    runtime.register(
        "reused-session".to_string(),
        Box::new(SharedBuffer::default()),
        Box::new(RegistryLockCheckingKiller {
            sessions: Arc::downgrade(&runtime.sessions),
            dropped_after_unlock: Arc::clone(&dropped_after_unlock),
        }),
    )?;

    runtime.register(
        "reused-session".to_string(),
        Box::new(SharedBuffer::default()),
        Box::new(RecordingKiller::default()),
    )?;

    assert!(dropped_after_unlock.load(Ordering::Acquire));
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn concurrent_api_kill_during_prompt_delivery_preserves_killed_status() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let project_root = temp_dir.path().join("project");
    std::fs::create_dir_all(&project_root)?;
    let pid_file = temp_dir.path().join("api-cancel-never-read.pid");
    let command = pty_runner::piped_prompt_probe_command(
        temp_dir.path(),
        "never-read",
        &pid_file.to_string_lossy(),
        None,
        vec![b'x'; 1024 * 1024],
    )?;
    let (launched_tx, launched_rx) = std::sync::mpsc::channel();
    let (writing_tx, writing_rx) = std::sync::mpsc::channel();
    let runtime = Arc::new(PromptCancellationApiRuntime {
        inner: LiveSessionRuntime::with_coven_home(temp_dir.path().to_path_buf()),
        command: Mutex::new(Some(command)),
        launched: Mutex::new(Some(launched_tx)),
        prompt_write_started: Mutex::new(Some(writing_tx)),
        await_root_exit_before_activate: None,
    });
    let body = serde_json::json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "cancel this blocked delivery"
    })
    .to_string();
    let launch_runtime = Arc::clone(&runtime);
    let launch_home = temp_dir.path().to_path_buf();
    let (response_tx, response_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let response = crate::api::handle_request_with_runtime(
            "POST",
            "/sessions",
            &launch_home,
            None,
            Some(&body),
            launch_runtime.as_ref(),
        );
        let _ = response_tx.send(response);
    });

    let session_id =
        receive_prompt_launch_notification(&launched_rx, &response_rx, PROMPT_DELIVERY_HANG_GUARD)?;
    let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
    // `activate` registers the session before it starts prompt delivery,
    // so the writer's entry event already proves registration; polling
    // the registry against a clock only added a race to lose.
    receive_prompt_delivery_phase(
        &writing_rx,
        "prompt writer entry before kill",
        PROMPT_DELIVERY_HANG_GUARD,
    )?;
    anyhow::ensure!(
        runtime
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(&session_id),
        "prompt delivery for {session_id} started before the API launch registered it"
    );

    let kill = crate::api::handle_request_with_runtime(
        "POST",
        &format!("/sessions/{session_id}/kill"),
        temp_dir.path(),
        None,
        None,
        runtime.as_ref(),
    )?;
    assert_eq!(kill.status, 202, "{}", kill.body);
    let launch = receive_prompt_delivery_phase(
        &response_rx,
        "launch response after kill",
        PROMPT_DELIVERY_HANG_GUARD,
    )?
    .context("API launch returned an error after concurrent kill")?;
    assert_eq!(launch.status, 500, "{}", launch.body);
    let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
    let row = crate::store::get_session(&conn, &session_id)?
        .context("cancelled API launch row remains present")?;
    assert_eq!(row.status, "killed");
    await_daemon_shutdown_descendant_exit(child_pid, "concurrent API cancellation")?;
    Ok(())
}

#[test]
fn main_session_unmarked_failure_preserves_admission_error() -> Result<()> {
    let runtime = LiveSessionRuntime::default();
    let mut launch = stream_launch_fixture("unstarted-main", "hello");
    launch.harness = "claude".into();
    let error = runtime
        .launch_main_session_observed(&launch, Duration::from_secs(60), || {
            Err(anyhow::anyhow!("original admission refusal"))
        })
        .expect_err("an admission refusal must not become startup success");
    assert_eq!(error.to_string(), "original admission refusal");
    assert!(runtime.main_session_starts.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn http_reason_phrase_names_bad_requests() {
    assert_eq!(http_reason_phrase(400), "Bad Request");
}

#[test]
fn http_reason_phrase_names_audit_capacity_failures() {
    assert_eq!(http_reason_phrase(507), "Insufficient Storage");
}

#[test]
fn http_reason_phrase_names_memory_detail_failures() {
    let phrases = [
        (413, http_reason_phrase(413)),
        (422, http_reason_phrase(422)),
        (503, http_reason_phrase(503)),
    ];

    assert_eq!(
        phrases,
        [
            (413, "Payload Too Large"),
            (422, "Unprocessable Content"),
            (503, "Service Unavailable"),
        ]
    );
    assert!(phrases.iter().all(|(_, phrase)| *phrase != "OK"));
}

#[test]
fn if_none_match_names_handles_lists_weak_tags_and_wildcards() {
    let etag = json_body_etag("[]");
    assert!(if_none_match_names(&etag, &etag));
    assert!(if_none_match_names(&format!("W/{etag}"), &etag));
    assert!(if_none_match_names(&format!("\"other\", {etag}"), &etag));
    assert!(if_none_match_names("*", &etag));
    assert!(!if_none_match_names("\"stale\"", &etag));
    assert_ne!(json_body_etag("[]"), json_body_etag("[1]"));
}

#[test]
fn conditional_writer_leaves_non_get_and_non_ok_responses_untagged() {
    let ok = crate::api::ApiResponse::json_body(200, "[]".to_string());
    let mut post = Vec::new();
    write_api_response_conditional(&mut post, &ok, "POST", None).expect("write");
    assert!(!String::from_utf8(post).expect("utf8").contains("ETag:"));
    let missing = crate::api::ApiResponse::json_body(404, "{}".to_string());
    let mut get = Vec::new();
    write_api_response_conditional(&mut get, &missing, "GET", Some("*")).expect("write");
    let get = String::from_utf8(get).expect("utf8");
    assert!(get.starts_with("HTTP/1.1 404 Not Found"), "got: {get}");
    assert!(!get.contains("ETag:"), "got: {get}");
}

#[cfg(unix)]
#[test]
fn sessions_get_carries_an_etag_and_answers_a_matching_tag_with_304() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let runtime = NoopSessionRuntime;
    let send = |request: String| {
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
        String::from_utf8(output).expect("utf8")
    };

    let first =
        send("GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n".to_string());
    assert!(first.starts_with("HTTP/1.1 200 OK"), "got: {first}");
    let etag = first
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .expect("a successful JSON GET carries an ETag")
        .to_string();

    let unchanged = send(format!(
        "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        unchanged.starts_with("HTTP/1.1 304 Not Modified"),
        "got: {unchanged}"
    );
    assert!(
        unchanged.contains(&format!("ETag: {etag}")),
        "got: {unchanged}"
    );
    assert!(
        unchanged.ends_with("\r\n\r\n"),
        "a 304 carries no body: {unchanged}"
    );
    assert!(
        !unchanged.contains("Content-Length"),
        "a 304 advertises no length: {unchanged}"
    );

    // Repeated If-None-Match lines are one list: the current tag in an
    // earlier line still matches.
    let repeated = send(format!(
        "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nIf-None-Match: \"stale\"\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        repeated.starts_with("HTTP/1.1 304 Not Modified"),
        "got: {repeated}"
    );

    let stale = send(
        "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: \"stale\"\r\nContent-Length: 0\r\n\r\n".to_string(),
    );
    assert!(stale.starts_with("HTTP/1.1 200 OK"), "got: {stale}");
    assert!(stale.contains(&format!("ETag: {etag}")), "got: {stale}");
    assert!(
        stale.ends_with("[]"),
        "a stale tag gets the full body: {stale}"
    );

    // Mutating SQLite directly (simulating another process or write route)
    // must immediately invalidate the cached store revision so the old tag
    // returns 200 OK with the updated payload instead of a stale 304.
    let conn = crate::store::open_store(&crate::api::store_path(temp.path())).expect("store");
    conn.execute(
        "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            "sess-304-invalidated",
            "/tmp",
            "codex",
            "invalidation check",
            "running",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
        ],
    )
    .expect("insert session");

    let after_write = send(format!(
        "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        after_write.starts_with("HTTP/1.1 200 OK"),
        "post-write poll must not return a stale 304: {after_write}"
    );
    assert!(
        after_write.contains("sess-304-invalidated"),
        "post-write response must include the new session: {after_write}"
    );
    let new_etag = after_write
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .expect("post-write response carries refreshed ETag")
        .to_string();
    assert_ne!(new_etag, etag);
    let refreshed_304 = send(format!(
        "GET /api/v1/sessions HTTP/1.1\r\nHost: x\r\nIf-None-Match: {new_etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        refreshed_304.starts_with("HTTP/1.1 304 Not Modified"),
        "matching refreshed ETag should short-circuit to 304: {refreshed_304}"
    );
}

#[cfg(unix)]
#[test]
fn sessions_get_with_pooled_observer_preserves_304_across_uncommitted_writes_and_refreshes_on_commit(
) {
    use crate::api::{SessionLaunch, SessionRuntime};
    use crate::store::pool::StorePool;
    use std::io::Cursor;

    struct PooledTestRuntime {
        pool: StorePool,
    }

    impl SessionRuntime for PooledTestRuntime {
        fn store_pool(&self) -> Option<&StorePool> {
            Some(&self.pool)
        }

        fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
            Ok(())
        }

        fn send_input(
            &self,
            _session_id: &str,
            _payload: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let writer = crate::store::open_store(&crate::api::store_path(temp.path())).expect("store");
    let runtime = PooledTestRuntime {
        pool: StorePool::default(),
    };
    let send = |request: String| {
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
        String::from_utf8(output).expect("utf8")
    };

    let first = send(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"
            .to_string(),
    );
    assert!(first.starts_with("HTTP/1.1 200 OK"), "got: {first}");
    let etag = first
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .expect("ETag present")
        .to_string();

    let hit_304 = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        hit_304.starts_with("HTTP/1.1 304 Not Modified"),
        "got: {hit_304}"
    );

    writer
        .execute_batch(
            "BEGIN IMMEDIATE;
             INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('sess-uncommitted', '/tmp', 'codex', 'pending', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
        )
        .expect("begin uncommitted write");
    let uncommitted_304 = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        uncommitted_304.starts_with("HTTP/1.1 304 Not Modified"),
        "uncommitted write must keep 304: {uncommitted_304}"
    );

    writer.execute_batch("ROLLBACK;").expect("rollback");
    let rollback_304 = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        rollback_304.starts_with("HTTP/1.1 304 Not Modified"),
        "rolled-back write must keep 304: {rollback_304}"
    );

    writer
        .execute(
            "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                "sess-pooled-committed",
                "/tmp",
                "codex",
                "committed",
                "running",
                "2026-01-01T00:00:00Z",
                "2026-01-01T00:00:00Z",
            ],
        )
        .expect("commit session");

    let after_commit = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        after_commit.starts_with("HTTP/1.1 200 OK"),
        "committed write must invalidate 304: {after_commit}"
    );
    assert!(
        after_commit.contains("sess-pooled-committed"),
        "response must include newly committed session: {after_commit}"
    );
    let refreshed_etag = after_commit
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .expect("refreshed ETag")
        .to_string();
    assert_ne!(refreshed_etag, etag);

    let refreshed_304 = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {refreshed_etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        refreshed_304.starts_with("HTTP/1.1 304 Not Modified"),
        "refreshed ETag must return 304: {refreshed_304}"
    );

    runtime.pool.clear();
    let after_clear_304 = send(format!(
        "GET /api/v1/sessions?limit=20 HTTP/1.1\r\nHost: x\r\nIf-None-Match: {refreshed_etag}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(
        after_clear_304.starts_with("HTTP/1.1 304 Not Modified"),
        "post-clear poll must recompute cleanly and still return 304: {after_clear_304}"
    );
}

#[cfg(unix)]
#[test]
fn http_keep_alive_serves_multiple_requests_and_honors_connection_close() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;

    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let runtime = NoopSessionRuntime;

    let pipelined = concat!(
        "GET /api/v1/health HTTP/1.1\r\nHost: coven\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
        "GET /api/v1/sessions HTTP/1.1\r\nHost: coven\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
        "GET /api/v1/sessions HTTP/1.1\r\nHost: coven\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        "GET /api/v1/health HTTP/1.1\r\nHost: coven\r\nConnection: keep-alive\r\nContent-Length: 0\r\n\r\n",
    );
    let mut input = Cursor::new(pipelined.as_bytes().to_vec());
    let mut output = Vec::new();
    handle_http_stream(
        &mut input,
        &mut output,
        temp.path(),
        None,
        &runtime,
        None,
        HostGuard::Disabled,
    )
    .expect("keep-alive stream ok");
    let text = String::from_utf8(output).expect("utf8");
    assert_eq!(
        text.matches("HTTP/1.1 200 OK").count(),
        3,
        "should serve the 2 keep-alive requests plus the closing request, then stop: {text}"
    );
    assert!(
        text.contains("X-Coven-Keep-Alive: 1\r\n"),
        "health response should advertise keep-alive support: {text}"
    );
    assert_eq!(
        text.matches("Connection: keep-alive\r\n").count(),
        2,
        "first two responses should stay open: {text}"
    );
    assert_eq!(
        text.matches("Connection: close\r\n").count(),
        1,
        "third response must honor Connection: close: {text}"
    );
}

#[cfg(unix)]
#[test]
fn handle_http_stream_converts_api_handler_error_to_json_500() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    std::fs::write(temp.path().join("familiars.toml"), "not = [valid")
        .expect("write malformed config");
    let request = b"GET /api/v1/familiars HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    let runtime = NoopSessionRuntime;

    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &runtime,
        None,
        HostGuard::Disabled,
    )
    .expect("handler errors should still write an HTTP response");

    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 500 Internal Server Error"),
        "got: {response}"
    );
    assert!(
        response.contains(r#""code":"internal_error""#),
        "got: {response}"
    );
}

#[test]
fn mobile_connection_observation_is_unavailable_on_tcp_ingress() {
    let home = tempfile::tempdir().unwrap();
    ensure_private_coven_home(home.path()).unwrap();
    let hosts = vec!["localhost".to_string()];
    let request = "POST /api/v1/internal/mobile/connections HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}";
    let mut input = std::io::Cursor::new(request.as_bytes());
    let mut output = Vec::new();
    handle_http_stream(
        &mut input,
        &mut output,
        home.path(),
        None,
        &crate::api::NoopSessionRuntime,
        None,
        HostGuard::Loopback {
            allowed_hosts: &hosts,
        },
    )
    .unwrap();
    let response = String::from_utf8(output).unwrap();
    assert!(response.starts_with("HTTP/1.1 404"), "{response}");
    assert!(!response.contains("\"transport\""), "{response}");
}

#[test]
fn main_session_events_preserves_transport_and_context_admission() {
    use crate::api::NoopSessionRuntime;
    let home = tempfile::tempdir().unwrap();
    ensure_private_coven_home(home.path()).unwrap();
    for (method, path, headers, body, status, code) in [
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: evil.example\r\n",
            "",
            403,
            "",
        ),
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: localhost\r\nOrigin: https://evil.example\r\n",
            "",
            403,
            "",
        ),
        (
            "GET",
            "/api/v9/main-session/events",
            "Host: localhost\r\n",
            "",
            404,
            "invalid_request",
        ),
        (
            "POST",
            "/api/v1/main-session/events",
            "Host: localhost\r\n",
            "",
            404,
            "not_found",
        ),
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: localhost\r\nLast-Event-ID: -1\r\n",
            "",
            400,
            "invalid_request",
        ),
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: localhost\r\nLast-Event-ID: 1\r\nLast-Event-ID: 2\r\n",
            "",
            400,
            "invalid_request",
        ),
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: localhost\r\n",
            r#"{"contextAdmission":null}"#,
            404,
            "main_session_not_found",
        ),
        (
            "GET",
            "/api/v1/main-session/events",
            "Host: localhost\r\n",
            "",
            404,
            "main_session_not_found",
        ),
        (
            "POST",
            "/api/v1/main-session/events",
            "Host: localhost\r\n",
            r#"{"contextAdmission":null}"#,
            403,
            "chat_context_forbidden",
        ),
    ] {
        let request = format!(
            "{method} {path} HTTP/1.1\r\n{headers}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut out = Vec::new();
        handle_http_stream(
            request.as_bytes(),
            &mut out,
            home.path(),
            None,
            &NoopSessionRuntime,
            None,
            HostGuard::Loopback { allowed_hosts: &[] },
        )
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.starts_with(&format!("HTTP/1.1 {status} ")),
            "{method} {path}: {text}"
        );
        assert!(text.contains(code), "{text}");
        assert!(
            !text.contains("text/event-stream"),
            "admission must precede stream headers"
        );
    }
}

#[cfg(unix)]
#[test]
fn handle_http_stream_rejects_oversize_body() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    // Claim a body larger than the cap; the handler must reject without
    // reading the body, so the bytes don't need to actually be present.
    let request = format!(
        "POST /api/v1/cast HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
        MAX_TCP_BODY_BYTES + 1
    );
    let mut stream = Cursor::new(request.into_bytes());
    let mut output: Vec<u8> = Vec::new();
    let runtime = NoopSessionRuntime;
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &runtime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Disabled,
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 413 Payload Too Large"),
        "got: {response}"
    );
    assert!(response.contains("payload_too_large"), "got: {response}");
}

#[cfg(unix)]
#[test]
fn handle_http_stream_guard_blocks_cross_origin() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1:3000\r\nOrigin: http://evil.example\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback { allowed_hosts: &[] },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {response}"
    );
}

#[cfg(unix)]
#[test]
fn handle_http_stream_guard_blocks_foreign_host() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback { allowed_hosts: &[] },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {response}"
    );
}

#[cfg(unix)]
#[test]
fn handle_http_stream_allow_host_permits_listed_host_and_origin() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    // A Tailscale-served request: the proxy forwards the tailnet FQDN as both
    // Host and Origin. Neither is loopback, but both are on the allowlist.
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: coven-host.taile46e90.ts.net\r\nOrigin: https://coven-host.taile46e90.ts.net\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback {
            allowed_hosts: &allowed,
        },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
}

#[cfg(unix)]
#[test]
fn handle_http_stream_allow_host_blocks_different_origin_port() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: coven-host.taile46e90.ts.net\r\nOrigin: https://coven-host.taile46e90.ts.net:4444\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback {
            allowed_hosts: &allowed,
        },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {response}"
    );
}

#[cfg(unix)]
#[test]
fn handle_http_stream_allow_host_still_blocks_unlisted_host() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    // Allowlisting one host must not open the guard for a different one.
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    let allowed = vec!["coven-host.taile46e90.ts.net".to_string()];
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback {
            allowed_hosts: &allowed,
        },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {response}"
    );
}

#[cfg(unix)]
#[test]
fn host_allowlist_match_is_case_and_port_insensitive() {
    let allowed = vec!["Coven-Host.Taile46E90.TS.net".to_string()];
    // Host: case-insensitive, and a forwarded port must not defeat the match.
    assert!(host_in_allowlist(
        Some("coven-host.taile46e90.ts.net:3000"),
        &allowed
    ));
    assert!(host_in_allowlist(
        Some("COVEN-HOST.TAILE46E90.TS.NET"),
        &allowed
    ));
    // Non-members and an empty allowlist never match.
    assert!(!host_in_allowlist(Some("evil.example"), &allowed));
    assert!(!host_in_allowlist(
        Some("coven-host.taile46e90.ts.net"),
        &[]
    ));
    assert!(!host_in_allowlist(None, &allowed));
}

#[cfg(unix)]
#[test]
fn origin_allowlist_requires_exact_https_origin() {
    let allowed = vec!["Coven-Host.Taile46E90.TS.net".to_string()];
    assert!(origin_in_allowlist(
        "https://coven-host.taile46e90.ts.net",
        &allowed
    ));
    assert!(origin_in_allowlist(
        "HTTPS://COVEN-HOST.TAILE46E90.TS.NET",
        &allowed
    ));
    assert!(!origin_in_allowlist(
        "http://coven-host.taile46e90.ts.net",
        &allowed
    ));
    assert!(!origin_in_allowlist(
        "https://coven-host.taile46e90.ts.net:4444",
        &allowed
    ));
    assert!(!origin_in_allowlist("https://evil.example", &allowed));
}

#[test]
fn allowed_origin_entries_with_a_scheme_or_path_never_match() {
    // Each entry would collapse into a bare authority if a trailing slash
    // were stripped before validation; the contract says they never match.
    for entry in [
        "example.com/",
        "https:///",
        "https://example.com/",
        "https://example.com/path",
        "https://example.com",
        "/",
        "",
    ] {
        assert_eq!(
            normalize_allowed_origin(entry),
            None,
            "{entry:?} must not normalize to an allowed origin"
        );
        assert!(
            !origin_in_allowlist("https://example.com", &[entry.to_string()]),
            "{entry:?} must not match https://example.com"
        );
    }
    assert_eq!(
        normalize_allowed_origin(" example.com:8443 ").as_deref(),
        Some("https://example.com:8443")
    );
    // The Origin side is just as strict: a serialized origin has no path.
    assert_eq!(normalize_https_origin("https://example.com/"), None);
    assert_eq!(normalize_https_origin("https:///"), None);
    assert_eq!(
        normalize_https_origin("https://example.com").as_deref(),
        Some("https://example.com")
    );
}

#[cfg(unix)]
#[test]
fn origin_allowlist_preserves_allowed_port() {
    let allowed = vec!["coven-host.taile46e90.ts.net:8443".to_string()];
    assert!(origin_in_allowlist(
        "https://coven-host.taile46e90.ts.net:8443",
        &allowed
    ));
    assert!(!origin_in_allowlist(
        "https://coven-host.taile46e90.ts.net",
        &allowed
    ));
}

#[cfg(unix)]
#[test]
fn is_loopback_host_accepts_only_real_loopback_addresses() {
    // Real loopback: the whole 127.0.0.0/8, ::1, and the localhost name.
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("127.0.0.2"));
    assert!(is_loopback_host("::1"));
    assert!(is_loopback_host("localhost"));
    // Hostnames that merely *start with* "127." must NOT pass: a DNS-rebinding
    // attacker can register 127.evil.com -> 127.0.0.1 and would otherwise slip
    // through a string-prefix check and defeat the loopback guard.
    assert!(!is_loopback_host("127.evil.com"));
    assert!(!is_loopback_host("127001.example.com"));
    assert!(!is_loopback_host("evil.example"));
    assert!(!is_loopback_host(""));
}

#[cfg(unix)]
#[test]
fn handle_http_stream_guard_allows_loopback_origin() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let request = b"GET /api/v1/health HTTP/1.1\r\nHost: localhost:3000\r\nOrigin: http://localhost:3000\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        Some(MAX_TCP_BODY_BYTES),
        HostGuard::Loopback { allowed_hosts: &[] },
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
}

#[test]
fn session_policy_http_rejects_invalid_utf8_and_oversize_before_effects() {
    for path in [
        "/api/v1/sessions/restricted",
        "/sessions/restricted",
        "/api/v1/sessions/restricted?source=wand",
    ] {
        for guard in [
            HostGuard::Disabled,
            HostGuard::Loopback { allowed_hosts: &[] },
        ] {
            for (length, body) in [(1, &b"\xff"[..]), (1_048_577, &b""[..])] {
                let temp = tempfile::tempdir().unwrap();
                let home = temp.path().join("must-not-exist");
                let mut request = format!(
                    "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n"
                )
                .into_bytes();
                request.extend_from_slice(body);
                let mut output = Vec::new();
                handle_http_stream(
                    std::io::Cursor::new(request),
                    &mut output,
                    &home,
                    None,
                    &PolicyUntouchedRuntime,
                    Some(MAX_SOCKET_BODY_BYTES),
                    guard,
                )
                .unwrap();
                assert!(!home.exists(), "denied HTTP request created store/home");
                let output = String::from_utf8(output).unwrap();
                let (status, code) = match guard {
                    HostGuard::Disabled => ("HTTP/1.1 400 Bad Request", "invalid_request"),
                    HostGuard::Loopback { .. } => ("HTTP/1.1 403 Forbidden", "forbidden"),
                };
                assert!(output.starts_with(status), "{output}");
                let payload: serde_json::Value =
                    serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1).unwrap();
                assert_eq!(payload["error"]["code"], code);
                assert!(payload.get("admission").is_none());
            }
        }
    }
}

#[test]
fn dispatch_http_is_refused_over_tcp_before_its_body_is_read() {
    for path in [
        "/api/v1/dispatched-sessions",
        "/dispatched-sessions",
        "/api/v1/dispatched-sessions?source=cave",
    ] {
        // The declared body never arrives: an answer proves it was not
        // awaited. Over owner-local IPC only an oversize length is
        // refused this early.
        for (guard, length, status, code) in [
            (
                HostGuard::Loopback { allowed_hosts: &[] },
                512,
                "HTTP/1.1 403 Forbidden",
                "forbidden",
            ),
            (
                HostGuard::Disabled,
                1_048_577,
                "HTTP/1.1 400 Bad Request",
                "invalid_request",
            ),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().join("must-not-exist");
            let request = format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {length}\r\n\r\n"
            );
            let mut output = Vec::new();
            handle_http_stream(
                std::io::Cursor::new(request),
                &mut output,
                &home,
                None,
                &PolicyUntouchedRuntime,
                Some(MAX_SOCKET_BODY_BYTES),
                guard,
            )
            .unwrap();
            assert!(!home.exists(), "refused dispatch created store/home");
            let output = String::from_utf8(output).unwrap();
            assert!(output.starts_with(status), "{output}");
            let payload: serde_json::Value =
                serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(payload["error"]["code"], code);
        }
    }
}

#[test]
fn session_policy_http_preserves_exact_refusal_digest_and_inert_discovery() -> Result<()> {
    let mut value: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../../spec/coven-session-policy/v1/fixtures/request.json"
    ))?;
    value["expiresAtUnixMs"] = serde_json::json!(UtcTime::now().timestamp_millis() + 300_000);
    value["launch"]["title"] = serde_json::json!("caf\u{e9}");
    let compact = value.to_string();
    let padded = format!(" \n{compact}\n ");
    for body in [&compact, &padded] {
        for guard in [
            HostGuard::Disabled,
            HostGuard::Loopback { allowed_hosts: &[] },
        ] {
            let temp = tempfile::tempdir()?;
            let home = temp.path().join("must-not-exist");
            let request = format!("POST /api/v1/sessions/restricted HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            let mut output = Vec::new();
            handle_http_stream(
                std::io::Cursor::new(request),
                &mut output,
                &home,
                None,
                &PolicyUntouchedRuntime,
                Some(MAX_SOCKET_BODY_BYTES),
                guard,
            )?;
            assert!(!home.exists());
            let output = String::from_utf8(output)?;
            let payload: serde_json::Value =
                serde_json::from_str(output.split_once("\r\n\r\n").unwrap().1)?;
            match guard {
                HostGuard::Disabled => {
                    assert!(output.starts_with("HTTP/1.1 409 Conflict"), "{output}");
                    assert_eq!(payload["admission"], "not_started");
                    assert_eq!(
                        payload["requestDigest"],
                        format!(
                            "sha256:{}",
                            crate::automations::contract::canonical_json::sha256_hex(
                                body.as_bytes()
                            )
                        )
                    );
                }
                HostGuard::Loopback { .. } => {
                    assert!(output.starts_with("HTTP/1.1 403 Forbidden"), "{output}");
                    assert_eq!(payload["error"]["code"], "forbidden");
                }
            }
        }
    }
    for guard in [
        HostGuard::Disabled,
        HostGuard::Loopback { allowed_hosts: &[] },
    ] {
        let temp = tempfile::tempdir()?;
        let home = temp.path().join("must-not-exist");
        let request = b"GET /api/v1/session-policy HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let mut output = Vec::new();
        handle_http_stream(
            std::io::Cursor::new(request),
            &mut output,
            &home,
            None,
            &PolicyUntouchedRuntime,
            Some(MAX_SOCKET_BODY_BYTES),
            guard,
        )?;
        assert!(!home.exists());
        let output = String::from_utf8(output)?;
        assert!(output.starts_with("HTTP/1.1 200 OK"), "{output}");
        assert_eq!(
            output.split_once("\r\n\r\n").unwrap().1,
            include_str!("../../../../../spec/coven-session-policy/v1/fixtures/discovery.json")
                .trim_end_matches('\n')
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn proposal_decision_http_route_preserves_transport_authority() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;

    for decision in ["approve", "reject"] {
        let proposal_id = uuid::Uuid::new_v4();
        let request = format!(
            "POST /api/v1/threads/proposals/{proposal_id}/{decision} HTTP/1.1\r\n\
             Host: localhost\r\nContent-Length: 2\r\n\r\n{{}}"
        );

        let tcp_home = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(tcp_home.path()).expect("ensure home");
        let mut tcp_stream = Cursor::new(request.as_bytes().to_vec());
        let mut tcp_output = Vec::new();
        handle_http_stream(
            &mut tcp_stream,
            &mut tcp_output,
            tcp_home.path(),
            None,
            &NoopSessionRuntime,
            None,
            HostGuard::Loopback { allowed_hosts: &[] },
        )
        .expect("handle TCP request");
        let tcp_response = String::from_utf8(tcp_output).expect("utf8");
        assert!(
            tcp_response.starts_with("HTTP/1.1 403 Forbidden"),
            "{decision}: {tcp_response}"
        );
        assert!(
            tcp_response.contains(r#""code":"transport_forbidden""#),
            "{decision}: {tcp_response}"
        );
        assert!(!tcp_home.path().join("coven.sqlite3").exists());

        let ipc_home = tempfile::tempdir().expect("tempdir");
        ensure_private_coven_home(ipc_home.path()).expect("ensure home");
        let mut ipc_stream = Cursor::new(request.as_bytes().to_vec());
        let mut ipc_output = Vec::new();
        handle_http_stream(
            &mut ipc_stream,
            &mut ipc_output,
            ipc_home.path(),
            None,
            &NoopSessionRuntime,
            None,
            HostGuard::Disabled,
        )
        .expect("handle owner-local request");
        let ipc_response = String::from_utf8(ipc_output).expect("utf8");
        assert!(
            ipc_response.starts_with("HTTP/1.1 404 Not Found"),
            "{decision}: {ipc_response}"
        );
        assert!(
            ipc_response.contains(r#""why":"proposal-not-found""#),
            "{decision}: {ipc_response}"
        );
    }
}

#[cfg(unix)]
#[test]
fn proposal_decision_http_route_preserves_typed_no_write_outcome() -> anyhow::Result<()> {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;

    let temp = tempfile::tempdir()?;
    ensure_private_coven_home(temp.path())?;
    let workspace = crate::api::tests::seed_warded_familiar(temp.path())?;
    std::fs::create_dir_all(workspace.join("reviewed"))?;
    std::fs::write(workspace.join("reviewed/skill.md"), "before")?;
    let staged = crate::api::tests::post_edits(
        temp.path(),
        r#"{"edits":[{"target":"reviewed/skill.md","contents":"after"}]}"#,
    )?;
    let staged: serde_json::Value = serde_json::from_str(&staged.body)?;
    let proposal_id = staged["proposalId"]
        .as_str()
        .context("proposal id")?
        .to_string();
    crate::ward::set_conditional_write_hook(
        workspace.canonicalize()?.join("reviewed/skill.md"),
        b"concurrent".to_vec(),
    );
    let request = format!(
        "POST /api/v1/threads/proposals/{proposal_id}/approve HTTP/1.1\r\n\
         Host: local\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    let mut stream = Cursor::new(request.into_bytes());
    let mut output = Vec::new();

    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        None,
        HostGuard::Disabled,
    )?;

    let response = String::from_utf8(output)?;
    assert!(
        response.starts_with("HTTP/1.1 500 Internal Server Error"),
        "{response}"
    );
    assert!(
        response.contains(r#""code":"ward_apply_failed""#),
        "{response}"
    );
    assert!(response.contains(r#""writeApplied":false"#), "{response}");
    assert!(
        !response.contains(r#""code":"internal_error""#),
        "{response}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn handle_http_stream_unix_path_ignores_origin() {
    use crate::api::NoopSessionRuntime;
    use std::io::Cursor;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let request =
        b"GET /api/v1/health HTTP/1.1\r\nHost: evil.example\r\nOrigin: http://evil.example\r\n\r\n";
    let mut stream = Cursor::new(Vec::from(&request[..]));
    let mut output: Vec<u8> = Vec::new();
    handle_http_stream(
        &mut stream,
        &mut output,
        temp.path(),
        None,
        &NoopSessionRuntime,
        None,
        HostGuard::Disabled,
    )
    .expect("handle ok");
    let response = String::from_utf8(output).expect("utf8");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
}

#[cfg(unix)]
#[test]
fn tcp_rejects_launch_policy_before_session_row_or_runtime_launch() -> Result<()> {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    struct LaunchDetectingRuntime(Arc<AtomicBool>);
    impl SessionRuntime for LaunchDetectingRuntime {
        fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> Result<()> {
            self.0.store(true, Ordering::Release);
            Ok(())
        }

        fn send_input(&self, _session_id: &str, _payload: &Value) -> Result<()> {
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    let temp = tempfile::tempdir()?;
    ensure_private_coven_home(temp.path())?;
    let project_root = temp.path().join("project");
    std::fs::create_dir_all(&project_root)?;
    let body = serde_json::json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "launchPolicy": {
            "approval": "never",
            "sandbox": "workspace-write",
            "addDirs": []
        },
        "prompt": "write artifacts/primary.md"
    })
    .to_string();
    let request = format!(
        "POST /api/v1/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let listener = bind_tcp_listener("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let coven_home = temp.path().to_path_buf();
    let launched = Arc::new(AtomicBool::new(false));
    let launched_for_server = Arc::clone(&launched);
    let server = thread::spawn(move || {
        let runtime = LaunchDetectingRuntime(launched_for_server);
        serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[])
    });

    let mut client = TcpStream::connect(addr)?;
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    client.write_all(request.as_bytes())?;
    let mut response = String::new();
    client.read_to_string(&mut response)?;
    server.join().expect("server thread")?;

    assert!(
        response.starts_with("HTTP/1.1 403 Forbidden"),
        "got: {response}"
    );
    assert!(response.contains(r#""code":"forbidden""#), "{response}");
    assert!(response.contains("owner-gated local IPC"), "{response}");
    assert!(!launched.load(Ordering::Acquire));
    let conn = crate::store::open_store(&temp.path().join(crate::STORE_FILE_NAME))?;
    assert!(crate::store::list_sessions(&conn)?.is_empty());
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_tcp_listener_serves_memory_overview_over_tcp() -> Result<()> {
    use crate::api::NoopSessionRuntime;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::thread;

    let temp = tempfile::tempdir()?;
    ensure_private_coven_home(temp.path())?;
    let memory_dir = temp.path().join("memory").join("sage");
    std::fs::create_dir_all(&memory_dir)?;
    std::fs::write(memory_dir.join("notes.md"), "Durable fact.")?;
    let listener = bind_tcp_listener("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let coven_home = temp.path().to_path_buf();
    let server = thread::spawn(move || {
        let runtime = NoopSessionRuntime;
        serve_next_tcp_connection(&listener, &coven_home, None, &runtime, &[])
    });

    let mut client = TcpStream::connect(addr)?;
    client.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    client.write_all(
        b"GET /api/v1/memory/overview HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n",
    )?;
    let mut response = String::new();
    client.read_to_string(&mut response)?;
    server.join().expect("server thread")?;

    assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
    assert!(response.contains(r#""entries":1"#), "got: {response}");
    assert!(response.contains(r#""detail":true"#), "got: {response}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_tcp_listener_rejects_non_loopback() {
    let error = bind_tcp_listener("0.0.0.0:0").expect_err("should reject wildcard bind");
    let msg = format!("{error:#}");
    assert!(
        msg.contains("non-loopback"),
        "unexpected error message: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn bind_api_socket_refuses_to_take_over_a_healthy_incumbent() {
    use crate::api::NoopSessionRuntime;
    use std::thread;
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let home = temp.path().to_path_buf();

    // Stand up an incumbent daemon: a bound socket plus a thread that answers
    // a single /health probe, reporting its authenticated peer pid.
    let incumbent = bind_api_socket(&home).expect("bind incumbent");
    let canonical_home = std::fs::canonicalize(&home).expect("canonicalize home");
    let socket = daemon_socket_path(&canonical_home)
        .to_string_lossy()
        .into_owned();
    let server_home = home.clone();
    let status = DaemonStatus {
        pid: std::process::id(),
        started_at: "2026-06-18T00:00:00Z".to_string(),
        socket,
        process_creation_time: None,
    };
    let server = thread::spawn(move || {
        serve_next_connection(&incumbent, &server_home, Some(status), &NoopSessionRuntime)
            .expect("serve health probe");
    });

    // A second daemon must NOT clobber the live socket. It should bail and
    // name the incumbent pid rather than unlink the inode out from under it.
    let error = bind_api_socket(&home).expect_err("must refuse takeover");
    server.join().expect("incumbent server thread");
    let msg = format!("{error:#}");
    assert!(
        msg.contains("refusing to take over") && msg.contains(&std::process::id().to_string()),
        "unexpected error: {msg}"
    );
}

#[cfg(unix)]
#[test]
fn bind_api_socket_reclaims_a_dead_socket_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    ensure_private_coven_home(temp.path()).expect("ensure home");
    let home = temp.path().to_path_buf();

    // A crashed daemon (SIGKILL bypasses Drop) leaves the socket file behind
    // with nothing listening — connecting refuses. Reclaiming it must still
    // succeed, otherwise the guard would wedge every restart.
    let dead = bind_api_socket(&home).expect("first bind");
    drop(dead); // closes the listener; the socket file lingers, unserved
    let reclaimed = bind_api_socket(&home);
    assert!(
        reclaimed.is_ok(),
        "should reclaim a dead socket: {reclaimed:?}"
    );
}

#[cfg(unix)]
#[test]
fn bind_api_socket_publishes_private_listener_atomically() -> Result<()> {
    let home = tempfile::tempdir()?;
    let listener = bind_api_socket_with_publisher(home.path(), |staged, target| {
        assert!(!target.exists());
        let metadata = std::fs::symlink_metadata(staged)?;
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
        assert!(staged.file_name().unwrap().len() <= target.file_name().unwrap().len());
        std::fs::hard_link(staged, target)
    })?;
    let client = UnixStream::connect(daemon_socket_path(home.path()))?;
    let (server, _) = listener.accept()?;
    assert_eq!(std::fs::read_dir(home.path())?.count(), 1);
    drop((client, server, listener));
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_api_socket_never_clobbers_a_raced_publication_target() -> Result<()> {
    let home = tempfile::tempdir()?;
    let result = bind_api_socket_with_publisher(home.path(), |staged, target| {
        std::fs::write(target, b"unrelated raced file")?;
        std::fs::hard_link(staged, target)
    });
    assert!(result.is_err());
    assert_eq!(
        std::fs::read(daemon_socket_path(home.path()))?,
        b"unrelated raced file"
    );
    assert_eq!(std::fs::read_dir(home.path())?.count(), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_api_socket_hardens_coven_home_permissions() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::set_permissions(temp_dir.path(), std::fs::Permissions::from_mode(0o755))?;

    let listener = bind_api_socket(temp_dir.path())?;
    drop(listener);

    let home_mode = std::fs::metadata(temp_dir.path())?.permissions().mode() & 0o777;
    assert_eq!(home_mode, 0o700);
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_api_socket_refuses_symlinked_socket_path() -> Result<()> {
    use std::os::unix::fs::symlink;
    let temp_dir = tempfile::tempdir()?;
    // Plant a symlink (to a real file) where the socket should be created.
    let decoy = temp_dir.path().join("decoy");
    std::fs::write(&decoy, b"x")?;
    symlink(&decoy, daemon_socket_path(temp_dir.path()))?;

    let error = bind_api_socket(temp_dir.path())
        .expect_err("a symlinked socket path must be refused (AUTH.md fail-closed)");
    assert!(
        error.to_string().contains("symlink"),
        "error should name the symlink cause, got: {error}"
    );
    // The guard must refuse before touching the link, so its target survives.
    assert!(
        decoy.exists(),
        "the symlink target must not be removed by the bind guard"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn bind_api_socket_refuses_non_socket_at_socket_path() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(daemon_socket_path(temp_dir.path()), b"not a socket")?;

    let error = bind_api_socket(temp_dir.path())
        .expect_err("a non-socket file at the socket path must be refused (AUTH.md fail-closed)");
    assert!(
        error.to_string().contains("not a socket"),
        "error should name the non-socket cause, got: {error}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn authenticated_relative_status_is_rewritten_to_the_canonical_socket() -> Result<()> {
    use std::{
        io::Write,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Instant,
    };

    fn relative_path(base: &Path, target: &Path) -> PathBuf {
        let base = base.components().collect::<Vec<_>>();
        let target = target.components().collect::<Vec<_>>();
        let shared = base
            .iter()
            .zip(&target)
            .take_while(|(left, right)| left == right)
            .count();
        let mut relative = PathBuf::new();
        for _ in shared..base.len() {
            relative.push("..");
        }
        for component in &target[shared..] {
            relative.push(component.as_os_str());
        }
        relative
    }

    let current_dir = std::fs::canonicalize(std::env::current_dir()?)?;
    let temp_dir = tempfile::Builder::new()
        .prefix("c")
        .rand_bytes(6)
        .tempdir()?;
    let coven_home = std::fs::canonicalize(temp_dir.path())?;
    ensure_private_coven_home(&coven_home)?;
    let socket = daemon_socket_path(&coven_home);
    assert_eq!(
        coven_home,
        std::fs::canonicalize(&coven_home)?,
        "relative-status fixture must measure and advertise its canonical home"
    );
    let workspace = std::fs::canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root"),
    )?;
    assert!(
        !coven_home.starts_with(&workspace),
        "relative-status fixture must not inherit checkout depth: {}",
        coven_home.display()
    );
    assert!(
        unix_socket_path_margin(&socket) >= MIN_TEST_SOCKET_PATH_MARGIN,
        "relative-status fixture needs at least {MIN_TEST_SOCKET_PATH_MARGIN} bytes of SUN_LEN headroom: {}",
        socket.display()
    );
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let relative_socket = relative_path(&current_dir, &std::fs::canonicalize(&socket)?)
        .to_string_lossy()
        .into_owned();
    let legacy_status = DaemonStatus {
        pid: std::process::id(),
        started_at: "2026-08-16T12:00:00Z".to_owned(),
        socket: relative_socket,
        process_creation_time: None,
    };
    write_status(&coven_home, &legacy_status)?;
    listener.set_nonblocking(true)?;
    let status_for_server = legacy_status.clone();
    let server = std::thread::spawn(move || -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let request = read_bounded_test_request(&mut stream, deadline)?;
                    assert!(request.starts_with("GET /health HTTP/1.1\r\n"));
                    let body = serde_json::json!({
                        "ok": true,
                        "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                        "covenVersion": crate::api::coven_version(),
                        "capabilities": {
                            "sessions": true,
                            "events": true,
                            "eventCursor": "sequence",
                            "structuredErrors": true
                        },
                        "daemon": status_for_server,
                    })
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )?;
                    return Ok(());
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => return Err(error.into()),
            }
        }
    });

    let state = background_server_status(&coven_home)?;
    server.join().expect("relative-status server")?;

    let running = match state {
        Some(DaemonStatusState::Running(status)) => status,
        other => anyhow::bail!("relative same-profile status was not running: {other:?}"),
    };
    let canonical_socket = std::fs::canonicalize(&socket)?;
    assert_eq!(Path::new(&running.socket), canonical_socket);
    let rewritten = read_status(&coven_home)?.expect("rewritten daemon status");
    assert_eq!(Path::new(&rewritten.socket), canonical_socket);
    Ok(())
}

#[cfg(unix)]
#[test]
fn copied_profile_status_cannot_select_another_profiles_socket() -> Result<()> {
    use std::{
        io::Write,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Instant,
    };

    fn serve_shutdown(
        listener: UnixListener,
        status: DaemonStatus,
        contacted: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<Result<()>> {
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(500);
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        contacted.store(true, Ordering::Release);
                        let _request = read_bounded_test_request(&mut stream, deadline)?;
                        let body = serde_json::json!({
                            "ok": true,
                            "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                            "capabilities": { "structuredErrors": true },
                            "daemon": status,
                        })
                        .to_string();
                        write!(
                            stream,
                            "HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        )?;
                        return Ok(());
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Ok(());
                        }
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        })
    }

    let root = tempfile::tempdir()?;
    let profile_a = root.path().join("profile-a");
    let profile_b = root.path().join("profile-b");
    ensure_private_coven_home(&profile_a)?;
    ensure_private_coven_home(&profile_b)?;
    let socket_b = daemon_socket_path(&profile_b);
    let listener_b = UnixListener::bind(&socket_b)?;
    std::fs::set_permissions(&socket_b, std::fs::Permissions::from_mode(0o600))?;
    let status_b = DaemonStatus {
        pid: std::process::id(),
        started_at: "2026-08-16T12:00:00Z".to_owned(),
        socket: std::fs::canonicalize(&socket_b)?
            .to_string_lossy()
            .into_owned(),
        process_creation_time: None,
    };
    write_status(&profile_a, &status_b)?;
    let contacted_b = Arc::new(AtomicBool::new(false));
    let server_b = serve_shutdown(listener_b, status_b, Arc::clone(&contacted_b));

    let cross_profile = stop_background_server(&profile_a);
    server_b.join().expect("profile B server thread")?;

    assert!(
        cross_profile.is_err(),
        "profile A must not accept profile B's copied status"
    );
    assert!(
        !contacted_b.load(Ordering::Acquire),
        "profile A connected to profile B's daemon"
    );

    let socket_a = daemon_socket_path(&profile_a);
    let listener_a = UnixListener::bind(&socket_a)?;
    std::fs::set_permissions(&socket_a, std::fs::Permissions::from_mode(0o600))?;
    let status_a = DaemonStatus {
        pid: std::process::id(),
        started_at: "2026-08-16T12:01:00Z".to_owned(),
        socket: std::fs::canonicalize(&socket_a)?
            .to_string_lossy()
            .into_owned(),
        process_creation_time: None,
    };
    write_status(&profile_a, &status_a)?;
    let contacted_a = Arc::new(AtomicBool::new(false));
    let server_a = serve_shutdown(listener_a, status_a, Arc::clone(&contacted_a));

    assert!(stop_background_server(&profile_a)?);
    server_a.join().expect("profile A server thread")?;
    assert!(
        contacted_a.load(Ordering::Acquire),
        "same-profile stop did not reach its daemon"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn serves_health_over_unix_socket() -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::thread;

    let temp_dir = tempfile::tempdir()?;
    let status = DaemonStatus {
        pid: 12345,
        started_at: "2026-04-27T10:00:00Z".to_string(),
        socket: daemon_socket_path(temp_dir.path())
            .to_string_lossy()
            .into_owned(),
        process_creation_time: None,
    };
    let listener = bind_api_socket(temp_dir.path())?;
    let home = temp_dir.path().to_path_buf();
    let runtime = LiveSessionRuntime::default();
    let server =
        thread::spawn(move || serve_next_connection(&listener, &home, Some(status), &runtime));

    let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
    stream.write_all(b"GET /health HTTP/1.1\r\nHost: coven\r\n\r\n")?;
    finish_daemon_request(&stream)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;

    server.join().expect("server thread panicked")?;
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.contains(r#""ok":true"#));
    assert!(response.contains(r#""apiVersion":"coven.daemon.v1""#));
    assert!(response.contains(r#""pid":12345"#));
    Ok(())
}

#[cfg(unix)]
#[test]
fn serves_memory_overview_over_unix_socket() -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::thread;

    let temp_dir = tempfile::tempdir()?;
    let memory_dir = temp_dir.path().join("memory").join("sage");
    std::fs::create_dir_all(&memory_dir)?;
    std::fs::write(memory_dir.join("notes.md"), "Durable fact.")?;
    let listener = bind_api_socket(temp_dir.path())?;
    let home = temp_dir.path().to_path_buf();
    let runtime = LiveSessionRuntime::default();
    let server = thread::spawn(move || serve_next_connection(&listener, &home, None, &runtime));

    let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
    stream.write_all(b"GET /api/v1/memory/overview HTTP/1.1\r\nHost: coven\r\n\r\n")?;
    finish_daemon_request(&stream)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    server.join().expect("server thread panicked")?;

    assert!(response.starts_with("HTTP/1.1 200 OK"), "got: {response}");
    assert!(response.contains(r#""entries":1"#), "got: {response}");
    assert!(response.contains(r#""detail":true"#), "got: {response}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn forwards_http_request_body_to_api() -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::thread;

    let temp_dir = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp_dir.path().join("coven.sqlite3"))?;
    crate::store::insert_session(
        &conn,
        &crate::store::SessionRecord {
            id: "session-1".to_string(),
            project_root: "/repo".to_string(),
            harness: "codex".to_string(),
            title: "hello from coven".to_string(),
            status: "running".to_string(),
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
        },
    )?;
    let listener = bind_api_socket(temp_dir.path())?;
    let home = temp_dir.path().to_path_buf();
    let runtime = LiveSessionRuntime::default();
    runtime.register(
        "session-1".to_string(),
        Box::new(SharedBuffer::default()),
        Box::new(RecordingKiller::default()),
    )?;
    let server = thread::spawn(move || serve_next_connection(&listener, &home, None, &runtime));

    let body = r#"{"data":"hello over socket"}"#;
    let request = format!(
        "POST /sessions/session-1/input HTTP/1.1\r\nHost: coven\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let mut stream = UnixStream::connect(daemon_socket_path(temp_dir.path()))?;
    stream.write_all(request.as_bytes())?;
    finish_daemon_request(&stream)?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;

    server.join().expect("server thread panicked")?;
    let events = crate::store::list_events(&conn, "session-1")?;
    assert!(response.starts_with("HTTP/1.1 202 Accepted"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "input");
    assert!(events[0].payload_json.contains("hello over socket"));
    Ok(())
}

#[test]
fn maintenance_failure_preserves_last_good_health_until_successful_refresh() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let store_path = home.join("coven.sqlite3");
    let conn = crate::store::open_store(&store_path)?;
    for (key, value) in [
        ("maintenance_last_prune_at", "2026-08-05T12:00:00Z"),
        ("maintenance_last_checkpoint_at", "2026-08-05T12:01:00Z"),
    ] {
        conn.execute(
            "INSERT INTO store_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            rusqlite::params![key, value],
        )?;
    }
    let writer = crate::event_writer::EventWriterHealth {
        state: "pressured".to_string(),
        queued_events: 7,
        queued_bytes: 8192,
        capacity_bytes: 2 * 1024 * 1024,
        dropped_output_events: 1,
        dropped_output_bytes: 512,
        connection_opens: 1,
        transactions: 3,
        committed_events: 12,
        last_error: None,
    };
    crate::store::refresh_storage_health_snapshot_from_connection_with_free_disk(
        home,
        &conn,
        crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
        Some(&writer),
    )?;
    let before = crate::store::cached_storage_health_with_free_disk(
        home,
        crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
        Some(&writer),
    )?;
    drop(conn);

    record_store_maintenance_failure_with_free_disk_check(
        home,
        "store maintenance pass failed: failed to read /private/home",
        Ok(crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES),
    );

    let degraded = crate::store::cached_storage_health_with_free_disk(
        home,
        crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
        None,
    )?;
    assert_eq!(degraded.status, "degraded");
    // File sizes are sampled live; closing the retained initialization
    // connection checkpoints WAL without refreshing cached maintenance data.
    assert_eq!(
        degraded.database_bytes,
        std::fs::metadata(&store_path)?.len()
    );
    assert_eq!(degraded.last_prune_at, before.last_prune_at);
    assert_eq!(degraded.last_checkpoint_at, before.last_checkpoint_at);
    assert_eq!(degraded.writer_backlog_events, 7);
    assert_eq!(degraded.writer_backlog_bytes, 8192);
    assert_eq!(
        degraded.last_maintenance_error.as_deref(),
        Some("maintenance pass failed")
    );

    crate::store::run_scheduled_maintenance(home, "2026-08-05T12:02:00Z")?;
    let conn = crate::store::open_initialized_store(&store_path)?;
    crate::store::refresh_storage_health_snapshot_from_connection_with_free_disk(
        home,
        &conn,
        crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
        None,
    )?;
    let recovered = crate::store::cached_storage_health_with_free_disk(
        home,
        crate::store::MAINTENANCE_MIN_FREE_DISK_BYTES,
        None,
    )?;
    assert_ne!(recovered.status, "degraded");
    assert!(recovered.last_maintenance_error.is_none());
    Ok(())
}
