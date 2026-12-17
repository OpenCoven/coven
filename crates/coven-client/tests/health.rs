#![cfg(unix)]

use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use coven_client::{
    probe_unix_daemon_health, shutdown_unix_daemon, ClientError, DaemonClient, DaemonEndpoint,
    LifecycleDaemonStatus, PresentationLabel, ReadEndpoint, UnixDaemonShutdown, WriteEndpoint,
    PROTOCOL_VERSION, REPLY_ATTRIBUTION_CONTRACT,
};

const HEALTH: &str = include_str!("../fixtures/health.json");
const ERROR: &str = include_str!("../fixtures/error.json");
const MIN_SOCKET_PATH_MARGIN: usize = 16;

fn unix_socket_path_margin(path: &Path) -> usize {
    let capacity = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    capacity.saturating_sub(path.as_os_str().as_bytes().len() + 1)
}

struct TestHome {
    path: PathBuf,
}

impl TestHome {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);

        let test_root = std::env::temp_dir();
        let path = loop {
            let candidate = test_root.join(format!(
                "c{:x}{:x}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("create test Coven home: {error}"),
            }
        };
        let path = fs::canonicalize(path).expect("canonicalize test Coven home");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                .expect("make test Coven home private");
        }
        Self { path }
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn dropping_test_home_keeps_the_shared_allocator_base() {
    let home = TestHome::new();
    let allocator_base = home.path.parent().expect("allocator base").to_path_buf();

    drop(home);

    assert!(
        allocator_base.is_dir(),
        "dropping one owned home must not remove the allocator base"
    );
}

#[test]
fn test_home_socket_path_is_checkout_independent_with_headroom() {
    let workspace = fs::canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .expect("workspace root"),
    )
    .expect("canonicalize workspace root");
    let home = TestHome::new();
    let socket = home.path.join("coven.sock");

    assert!(
        !home.path.starts_with(workspace),
        "test home must not inherit checkout depth: {}",
        home.path.display()
    );
    assert!(
        unix_socket_path_margin(&socket) >= MIN_SOCKET_PATH_MARGIN,
        "test socket needs at least {MIN_SOCKET_PATH_MARGIN} bytes of SUN_LEN headroom: {}",
        socket.display()
    );
}

#[cfg(unix)]
fn serve_once(home: &Path, status: u16, body: String) -> std::thread::JoinHandle<()> {
    serve_responses(home, vec![("/api/v1/health".to_owned(), status, body)])
}

#[cfg(unix)]
fn serve_responses(
    home: &Path,
    responses: Vec<(String, u16, String)>,
) -> std::thread::JoinHandle<()> {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let socket = home.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind test daemon socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make test daemon socket owner-only");
    serve_bound_responses(listener, responses)
}

fn serve_bound_responses(
    listener: std::os::unix::net::UnixListener,
    responses: Vec<(String, u16, String)>,
) -> std::thread::JoinHandle<()> {
    use std::io::{Read, Write};

    std::thread::spawn(move || {
        for (expected_path, status, body) in responses {
            let (mut stream, _) = listener.accept().expect("accept client request");
            let mut request = String::new();
            stream
                .read_to_string(&mut request)
                .expect("read client request");
            if expected_path == "<peer-check>" {
                assert!(
                    request.is_empty(),
                    "capability peer check must not send request bytes"
                );
                continue;
            }
            assert!(
                request.starts_with(&format!("GET {expected_path} HTTP/1.1\r\n"))
                    || request.starts_with(&format!("POST {expected_path} HTTP/1.1\r\n"))
            );
            let response = format!(
                "HTTP/1.1 {status} test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write daemon response");
        }
    })
}

#[cfg(unix)]
fn serve_raw_response_then_hold(
    home: &Path,
    response: String,
    hold_open: std::time::Duration,
) -> std::thread::JoinHandle<()> {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let socket = home.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind test daemon socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make test daemon socket owner-only");
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept client request");
        let mut request = String::new();
        stream
            .read_to_string(&mut request)
            .expect("read client request");
        stream
            .write_all(response.as_bytes())
            .expect("write daemon response");
        stream.flush().expect("flush daemon response");
        std::thread::sleep(hold_open);
    })
}

fn health_with_capabilities(capabilities: serde_json::Value) -> String {
    let mut health: serde_json::Value = serde_json::from_str(HEALTH).expect("parse health fixture");
    health["capabilities"] = capabilities;
    health.to_string()
}

/// The listing with no query at all, which the inherited route answers with
/// the unpaginated `SessionRecord[]`.
fn unpaginated_sessions_read() -> ReadEndpoint {
    ReadEndpoint::Sessions {
        limit: None,
        cursor: None,
        include_archived: false,
    }
}

#[test]
fn lifecycle_client_rejects_non_utf8_home_before_creating_daemon_artifacts() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt, time::Duration};

    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root");
    let mut home_name = format!("client-{}-", std::process::id()).into_bytes();
    home_name.push(0xff);
    let home = workspace.join("c").join(OsString::from_vec(home_name));

    let probe_error = probe_unix_daemon_health(&home, Duration::from_millis(10))
        .expect_err("lifecycle discovery must reject a non-UTF-8 profile");
    assert!(
        probe_error.to_string().contains("valid UTF-8"),
        "probe error must explain the JSON path requirement: {probe_error}"
    );

    let expected = LifecycleDaemonStatus {
        pid: std::process::id(),
        started_at: "2026-08-16T18:29:29Z".to_owned(),
        socket: "unpublished".to_owned(),
    };
    let shutdown_error = shutdown_unix_daemon(&home, &expected, Duration::from_millis(10))
        .expect_err("shutdown discovery must reject a non-UTF-8 profile");
    assert!(
        shutdown_error.to_string().contains("valid UTF-8"),
        "shutdown error must explain the JSON path requirement: {shutdown_error}"
    );
    assert!(!home.join("coven.sock").exists());
    assert!(!home.join("daemon.json").exists());
}

#[cfg(unix)]
fn serve_health_then_stall_write(home: &Path) -> std::thread::JoinHandle<()> {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let socket = home.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind test daemon socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make test daemon socket owner-only");
    std::thread::spawn(move || {
        // First connection: negotiate health normally, over its own socket
        // connection (the client never reuses connections).
        let (mut stream, _) = listener.accept().expect("accept health request");
        let mut request = String::new();
        stream
            .read_to_string(&mut request)
            .expect("read health request");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            HEALTH.len(),
            HEALTH
        );
        stream
            .write_all(response.as_bytes())
            .expect("write health response");
        drop(stream);

        // Second connection: accept but deliberately never read from it, so
        // a large dependent request's write fills the kernel socket buffer
        // (8KB by default on macOS/Linux) and cannot complete without the
        // client-side write deadline.
        let (stream, _) = listener.accept().expect("accept stalled request");
        std::thread::sleep(std::time::Duration::from_secs(10));
        drop(stream);
    })
}

#[cfg(unix)]
#[test]
fn oversized_request_bodies_are_rejected_before_any_connection_attempt() {
    let home = TestHome::new();
    let server = serve_once(&home.path, 200, HEALTH.to_string());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("negotiate health");

    let oversized_body = serde_json::json!({ "padding": "a".repeat(5 * 1024 * 1024) });
    let error = client
        .post_empty(
            WriteEndpoint::SessionInput {
                session_id: "session-1".to_owned(),
            },
            &oversized_body,
        )
        .expect_err(
            "an oversized body must be rejected before any I/O, since the daemon would \
             otherwise reset the connection instead of returning a structured 413",
        );

    assert!(matches!(
        error,
        ClientError::RequestTooLarge { max_bytes, .. } if max_bytes == 4 * 1024 * 1024
    ));

    // Only the health request above should have reached the daemon: the
    // oversized POST must never open a second connection, so the server
    // thread (which only expects a single accept()) joins cleanly instead
    // of hanging on a second `accept()` that never arrives.
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn a_stalled_daemon_connection_bounds_the_write_phase_of_a_dependent_request() {
    let home = TestHome::new();
    let server = serve_health_then_stall_write(&home.path);
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client
        .health()
        .expect("negotiate health over the first connection");

    // Larger than the platform's default AF_UNIX socket buffer (8KB on
    // macOS/Linux, and comfortably under the 4MiB request-body cap), so the
    // write cannot complete without the peer ever reading it.
    let body = serde_json::json!({ "padding": "a".repeat(256 * 1024) });
    let started = std::time::Instant::now();

    let error = client
        .post_empty(
            WriteEndpoint::SessionInput {
                session_id: "session-1".to_owned(),
            },
            &body,
        )
        .expect_err(
            "a daemon that accepts a connection but never reads from it must not block \
             the caller's write forever",
        );

    assert!(matches!(error, ClientError::Io { .. }));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(8),
        "the write phase must be bounded by the request deadline, not the server's 10s stall"
    );

    // The server thread's second `accept()` only unblocks once the client
    // above drops its connection (after timing out) or the process exits;
    // deliberately do not join it here to avoid re-waiting out its sleep.
    drop(server);
}

#[cfg(unix)]
#[test]
fn negotiates_the_v1_health_contract_and_structured_errors() {
    let home = TestHome::new();
    let server = serve_once(&home.path, 200, HEALTH.to_string());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let health = client.health().expect("negotiate health");

    assert_eq!(health.api_version, PROTOCOL_VERSION);
    assert!(health.capabilities.structured_errors);
    server.join().expect("server thread");
}

#[test]
fn raw_json_request_preserves_forbidden_response_bytes() {
    let home = TestHome::new();
    let body = " {\"error\":{\"code\":\"forbidden\",\"message\":\"denied\"}}\n";
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, HEALTH.to_owned()),
            (
                "/api/v1/familiars/sage/edits".to_owned(),
                403,
                body.to_owned(),
            ),
        ],
    );
    let mut client =
        DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
    let response = client
        .request_json(
            "POST",
            "/api/v1/familiars/sage/edits",
            Some(&serde_json::json!({"edits": []})),
        )
        .expect("HTTP rejection is a completed response");
    assert_eq!(response.status, 403);
    assert_eq!(response.body, body.as_bytes());
    server.join().expect("daemon thread");
}

#[test]
fn raw_json_request_preserves_root_health_identity() {
    let home = TestHome::new();
    let body = lifecycle_health(&lifecycle_status(&home.path));
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, HEALTH.to_owned()),
            ("/health".to_owned(), 200, body.clone()),
        ],
    );
    let mut client =
        DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
    let response = client
        .request_json("GET", "/health", None)
        .expect("read raw lifecycle health after negotiation");
    assert_eq!(response.status, 200);
    assert_eq!(response.body, body.as_bytes());
    server.join().expect("daemon thread");
}

#[test]
fn raw_json_request_rejects_truncated_response_framing() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    for truncated in [
        "",
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\n",
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 4\r\n\r\n{}",
    ] {
        let home = TestHome::new();
        let socket = home.path.join("coven.sock");
        let listener = UnixListener::bind(&socket).expect("bind daemon");
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("protect socket");
        let server = std::thread::spawn(move || {
            for (path, response) in [
                (
                    "/api/v1/health",
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{HEALTH}",
                        HEALTH.len()
                    ),
                ),
                ("/api/v1/familiars/sage/edits", truncated.to_owned()),
            ] {
                let (mut stream, _) = listener.accept().expect("accept request");
                let mut request = String::new();
                stream.read_to_string(&mut request).expect("read request");
                assert!(request.lines().next().unwrap().contains(path));
                stream
                    .write_all(response.as_bytes())
                    .expect("write response");
            }
        });
        let mut client =
            DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
        let error = client
            .request_json("POST", "/api/v1/familiars/sage/edits", None)
            .expect_err("a truncated 403 must not become a completed raw response");
        assert!(
            matches!(
                error,
                ClientError::InvalidHttpResponse(ref message)
                    if message == "connection closed before response completed"
            ),
            "unexpected error for {truncated:?}: {error}"
        );
        server.join().expect("daemon thread");
    }
}

#[test]
fn raw_json_request_sends_method_target_and_json_without_changing_typed_capabilities() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind daemon");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("protect socket");
    let health = health_with_capabilities(serde_json::json!({
        "sessions": false,
        "structuredErrors": true
    }));
    let payload = serde_json::json!({"text": "quoted \" value", "edits": []});
    let expected_body = serde_json::to_string(&payload).expect("serialize fixture");
    let server = std::thread::spawn(move || {
        for expected in [
            "GET /api/v1/health HTTP/1.1\r\n",
            "PATCH /api/v1/familiars/sage/edits?mode=review HTTP/1.1\r\n",
            "",
        ] {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut request = String::new();
            stream.read_to_string(&mut request).expect("read request");
            if expected.is_empty() {
                assert!(
                    request.is_empty(),
                    "typed capability rejection leaked bytes"
                );
                continue;
            }
            assert!(
                request.starts_with(expected),
                "unexpected request: {request}"
            );
            let response = if expected.starts_with("GET") {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health}",
                    health.len()
                )
            } else {
                assert_eq!(request.split_once("\r\n\r\n").unwrap().1, expected_body);
                assert!(
                    request.contains(&format!("\r\nContent-Length: {}\r\n", expected_body.len()))
                );
                "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".to_owned()
            };
            stream
                .write_all(response.as_bytes())
                .expect("write response");
        }
    });
    let mut client =
        DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
    let response = client
        .request_json(
            "PATCH",
            "/api/v1/familiars/sage/edits?mode=review",
            Some(&payload),
        )
        .expect("send a raw route without assuming session capabilities");
    assert_eq!(response.status, 204);
    assert!(response.body.is_empty());
    assert!(matches!(
        client.get_json::<serde_json::Value>(unpaginated_sessions_read()),
        Err(ClientError::CapabilityUnavailable {
            capability: "sessions"
        })
    ));
    server.join().expect("daemon thread");
}

#[test]
fn raw_json_request_rejects_invalid_method_and_target_before_io() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind daemon");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("protect socket");
    listener.set_nonblocking(true).expect("nonblocking accept");
    let mut client =
        DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
    for (method, target) in [
        ("", "/api/v1/health"),
        ("GET\r\nX: injected", "/api/v1/health"),
        ("GET POST", "/api/v1/health"),
        ("GÉT", "/api/v1/health"),
        ("GET", "/api/v1/health\r\nX: injected"),
        ("GET", "/api/v1/health HTTP/1.1"),
        ("GET", "/api/v1/health\0"),
        ("GET", "/api/v1/health#fragment"),
        ("GET", "http://coven/api/v1/health"),
        ("GET", "//coven/api/v1/health"),
        ("GET", "/api/v1"),
        ("GET", "/other"),
        ("POST", "/health"),
        ("GET", "/health?extra=1"),
        ("GET", "/health/"),
    ] {
        assert!(
            matches!(
                client.request_json(method, target, None),
                Err(ClientError::InvalidRouteParameter(_))
            ),
            "invalid request was not rejected: {method:?} {target:?}"
        );
        assert!(
            matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "invalid request attempted transport I/O"
        );
    }
}

#[test]
fn raw_json_request_binds_peer_and_renegotiates_only_on_next_call() {
    let home = TestHome::new();
    let original = serve_once(&home.path, 200, HEALTH.to_owned());
    let mut client =
        DaemonClient::new(DaemonEndpoint::discover(&home.path).expect("discover daemon"));
    client.health().expect("negotiate original");
    original.join().expect("original daemon");
    let socket = home.path.join("coven.sock");
    fs::rename(&socket, home.path.join(".retired")).expect("retire socket");
    let replacement = serve_responses(
        &home.path,
        vec![
            ("<peer-check>".to_owned(), 200, String::new()),
            ("/api/v1/health".to_owned(), 200, HEALTH.to_owned()),
            (
                "/api/v1/familiars/sage/edits".to_owned(),
                403,
                ERROR.to_owned(),
            ),
        ],
    );
    let error = client
        .request_json("POST", "/api/v1/familiars/sage/edits", None)
        .expect_err("replacement must receive no request bytes");
    assert!(matches!(error, ClientError::DaemonInstanceChanged));
    let response = client
        .request_json("POST", "/api/v1/familiars/sage/edits", None)
        .expect("a separate call renegotiates");
    assert_eq!(response.status, 403);
    replacement.join().expect("replacement daemon");
}

#[test]
fn host_operations_send_the_selected_castle_and_poll_on_the_same_route() {
    use coven_client::host::{HostOperation, HostRun};
    let home = TestHome::new();
    let mut health: serde_json::Value = serde_json::from_str(HEALTH).unwrap();
    health["capabilities"]["hostSync"] = true.into();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".into(), 200, health.to_string()),
            (
                "/api/v1/host/status".into(),
                200,
                r#"{"castle":"demo"}"#.into(),
            ),
            (
                "/api/v1/host/castles/research/sync".into(),
                202,
                r#"{"id":"ticket"}"#.into(),
            ),
            (
                "/api/v1/host/castles/research/result".into(),
                200,
                r#"{"phase":"synced"}"#.into(),
            ),
        ],
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());
    assert_eq!(
        client.host(HostOperation::Status).unwrap()["castle"],
        "demo"
    );
    let ticket: HostRun = serde_json::from_value(
        client
            .host_for_castle("research", HostOperation::Sync)
            .unwrap(),
    )
    .unwrap();
    let result = client
        .host_for_castle("research", HostOperation::Result(ticket))
        .unwrap();
    assert_eq!(result["phase"], "synced");
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn old_daemon_refuses_host_operation_before_transmission() {
    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, HEALTH.to_owned()),
            ("<peer-check>".to_owned(), 0, String::new()),
        ],
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());
    assert!(matches!(
        client.host(coven_client::host::HostOperation::Sync),
        Err(ClientError::CapabilityUnavailable {
            capability: "hostSync"
        })
    ));
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn an_older_daemon_is_never_asked_to_resolve_an_attribution() {
    let home = TestHome::new();
    // Health without `replyAttributionContracts`, and nothing else: a
    // request to an attribution route would find no listener and fail.
    let server = serve_once(&home.path, 200, HEALTH.to_owned());
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());

    let shown = client
        .resolve_reply_attribution(&serde_json::json!({ "reference": {} }))
        .expect("an older daemon is a presentation state, not an error");
    assert!(!shown.verified);
    assert_eq!(shown.label, PresentationLabel::Unverified);
    assert_eq!(shown.reasons, vec!["daemon_unsupported".to_owned()]);
    assert!(!shown.can_continue);
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn a_daemon_with_another_attribution_contract_is_not_asked_either() {
    let home = TestHome::new();
    let server = serve_once(
        &home.path,
        200,
        health_with_capabilities(serde_json::json!({
            "sessions": true,
            "events": true,
            "structuredErrors": true,
            "replyAttributionContracts": ["coven.reply_attribution.v9"],
        })),
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());

    let shown = client
        .resolve_reply_attribution(&serde_json::json!({ "reference": {} }))
        .unwrap();
    assert_eq!(shown.reasons, vec!["daemon_unsupported".to_owned()]);
    server.join().unwrap();
}

#[cfg(unix)]
fn attribution_health() -> String {
    health_with_capabilities(serde_json::json!({
        "sessions": true,
        "events": true,
        "structuredErrors": true,
        "replyAttributionContracts": [REPLY_ATTRIBUTION_CONTRACT],
    }))
}

#[cfg(unix)]
#[test]
fn a_capable_daemon_is_asked_and_its_answer_is_presented() {
    let home = TestHome::new();
    let answer = serde_json::json!({
        "contract": REPLY_ATTRIBUTION_CONTRACT,
        "state": "verified",
        "label": "direct_quotation",
        "reasons": [],
        "author": { "familiarId": "nova", "harness": "claude", "bindingDigest": "d" },
        "continuation": { "eligible": true },
    });
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, attribution_health()),
            (
                "/api/v1/attribution/resolve".to_owned(),
                200,
                answer.to_string(),
            ),
        ],
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());

    let shown = client
        .resolve_reply_attribution(&serde_json::json!({ "reference": {} }))
        .unwrap();
    assert!(shown.verified);
    assert_eq!(shown.label, PresentationLabel::DirectQuotation);
    assert_eq!(shown.speaker.as_deref(), Some("nova"));
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn a_refused_or_unknown_reference_is_presented_as_unverified() {
    let home = TestHome::new();
    let refusal = serde_json::json!({
        "error": {
            "code": "attribution_not_found",
            "message": "No attributable reply matches this request.",
        }
    });
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, attribution_health()),
            (
                "/api/v1/attribution/resolve".to_owned(),
                404,
                refusal.to_string(),
            ),
        ],
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());

    let shown = client
        .resolve_reply_attribution(&serde_json::json!({ "reference": {} }))
        .unwrap();
    assert!(!shown.verified);
    assert_eq!(shown.reasons, vec!["not_found".to_owned()]);
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn any_other_daemon_failure_stays_an_error_and_is_never_shown_as_verified() {
    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, attribution_health()),
            (
                "/api/v1/attribution/resolve".to_owned(),
                500,
                ERROR.to_owned(),
            ),
        ],
    );
    let mut client = DaemonClient::new(DaemonEndpoint::discover(&home.path).unwrap());

    assert!(client
        .resolve_reply_attribution(&serde_json::json!({ "reference": {} }))
        .is_err());
    server.join().unwrap();
}

#[cfg(unix)]
#[test]
fn missing_sessions_capability_blocks_sessions_but_not_events() {
    let home = TestHome::new();
    let health = health_with_capabilities(serde_json::json!({
        "events": true,
        "eventCursor": "sequence",
        "structuredErrors": true
    }));
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, health),
            ("<peer-check>".to_owned(), 0, String::new()),
            (
                "/api/v1/events?sessionId=session-1".to_owned(),
                200,
                r#"{"events":[]}"#.to_owned(),
            ),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("health remains a valid v1 response");
    let error = client
        .get_json::<serde_json::Value>(unpaginated_sessions_read())
        .expect_err("sessions must be blocked before request transmission");
    assert!(
        error.to_string().contains("capabilities.sessions"),
        "unexpected error: {error}"
    );

    let events: serde_json::Value = client
        .get_json(coven_client::ReadEndpoint::Events {
            session_id: "session-1".to_owned(),
            after_seq: None,
            limit: None,
        })
        .expect("unrelated supported events remain usable");
    assert_eq!(events["events"], serde_json::json!([]));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn missing_events_capability_blocks_events_but_not_sessions() {
    let home = TestHome::new();
    let health = health_with_capabilities(serde_json::json!({
        "sessions": true,
        "eventCursor": "sequence",
        "structuredErrors": true
    }));
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, health),
            ("<peer-check>".to_owned(), 0, String::new()),
            (
                "/api/v1/sessions".to_owned(),
                200,
                r#"{"sessions":[]}"#.to_owned(),
            ),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("health remains a valid v1 response");
    let error = client
        .get_json::<serde_json::Value>(coven_client::ReadEndpoint::Events {
            session_id: "session-1".to_owned(),
            after_seq: None,
            limit: None,
        })
        .expect_err("events must be blocked before request transmission");
    assert!(
        error.to_string().contains("capabilities.events"),
        "unexpected error: {error}"
    );

    let sessions: serde_json::Value = client
        .get_json(unpaginated_sessions_read())
        .expect("unrelated supported sessions remain usable");
    assert_eq!(sessions["sessions"], serde_json::json!([]));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn a_session_page_read_sends_the_daemon_cursor_and_archive_filter() {
    let home = TestHome::new();
    let health = health_with_capabilities(serde_json::json!({
        "sessions": true,
        "events": true,
        "eventCursor": "sequence",
        "structuredErrors": true
    }));
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, health),
            (
                "/api/v1/sessions?limit=2&cursor=Y3Vyc29y&includeArchived=true".to_owned(),
                200,
                r#"{"sessions":[],"next_cursor":null}"#.to_owned(),
            ),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("health remains a valid v1 response");
    let page: serde_json::Value = client
        .get_json(ReadEndpoint::Sessions {
            limit: Some(2),
            cursor: Some("Y3Vyc29y".to_owned()),
            include_archived: true,
        })
        .expect("the paginated envelope is reachable from the typed client");

    assert_eq!(page["sessions"], serde_json::json!([]));
    // `get` rather than `[]`: indexing a missing key also yields `Null`, so an
    // `assert_eq!(page["next_cursor"], Null)` would pass against a body that
    // spelled the continuation key any other way — including the camelCase
    // `nextCursor` of the event envelope, which this route does not emit.
    assert_eq!(
        page.get("next_cursor"),
        Some(&serde_json::Value::Null),
        "the daemon's snake_case continuation key must survive the typed read"
    );
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn a_session_page_cursor_outside_the_daemon_alphabet_is_never_sent() {
    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![("/api/v1/health".to_owned(), 200, HEALTH.to_string())],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("health remains a valid v1 response");
    let error = client
        .get_json::<serde_json::Value>(ReadEndpoint::Sessions {
            limit: None,
            cursor: Some("cursor&limit=999".to_owned()),
            include_archived: false,
        })
        .expect_err("a forged cursor must be rejected before request transmission");

    assert!(
        matches!(error, ClientError::InvalidRouteParameter(_)),
        "unexpected error: {error}"
    );
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn missing_event_cursor_blocks_cursor_reads_but_not_plain_event_reads() {
    let home = TestHome::new();
    let health = health_with_capabilities(serde_json::json!({
        "sessions": true,
        "events": true,
        "structuredErrors": true
    }));
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, health),
            ("<peer-check>".to_owned(), 0, String::new()),
            (
                "/api/v1/events?sessionId=session-1".to_owned(),
                200,
                r#"{"events":[]}"#.to_owned(),
            ),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client.health().expect("health remains a valid v1 response");
    let error = client
        .get_json::<serde_json::Value>(coven_client::ReadEndpoint::Events {
            session_id: "session-1".to_owned(),
            after_seq: Some(7),
            limit: None,
        })
        .expect_err("cursor reads must be blocked before request transmission");
    assert!(
        error.to_string().contains("capabilities.eventCursor"),
        "unexpected error: {error}"
    );

    let events: serde_json::Value = client
        .get_json(coven_client::ReadEndpoint::Events {
            session_id: "session-1".to_owned(),
            after_seq: None,
            limit: None,
        })
        .expect("plain reads do not require the cursor capability");
    assert_eq!(events["events"], serde_json::json!([]));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn rejects_an_incompatible_health_version() {
    let home = TestHome::new();
    let server = serve_once(
        &home.path,
        200,
        HEALTH.replace(PROTOCOL_VERSION, "coven.daemon.v2"),
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client.health().expect_err("reject incompatible protocol");

    assert!(matches!(
        error,
        ClientError::ProtocolVersion {
            expected,
            actual
        } if expected == PROTOCOL_VERSION && actual == "coven.daemon.v2"
    ));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn preserves_structured_daemon_error_fields() {
    let home = TestHome::new();
    let server = serve_once(&home.path, 409, ERROR.to_string());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client.health().expect_err("preserve daemon error");

    assert!(matches!(
        error,
        ClientError::Daemon {
            status: 409,
            error
        } if error.code == "session_not_live"
            && error.message == "Session is not live."
            && error.details == serde_json::json!({ "sessionId": "session-1" })
    ));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn preserves_http_status_for_an_unstructured_daemon_error() {
    let home = TestHome::new();
    let server = serve_once(&home.path, 502, "upstream unavailable".to_owned());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client
        .health()
        .expect_err("preserve unstructured daemon status");

    assert!(matches!(error, ClientError::HttpStatus(502)));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn discovers_only_an_owner_local_unix_socket() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};

    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let _listener = UnixListener::bind(&socket).expect("bind test daemon socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make test daemon socket owner-only");

    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");

    assert!(endpoint.is_owner_local());
}

#[test]
fn discovery_retains_published_socket_when_staging_link_is_removed() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let home = TestHome::new();
    let staged = home.path.join(".staged");
    let published = home.path.join("coven.sock");
    let listener = UnixListener::bind(&staged).expect("bind staged daemon socket");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).expect("protect staged socket");
    fs::hard_link(&staged, &published).expect("publish private daemon socket");

    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover published socket");
    fs::remove_file(&staged).expect("remove staging alias after discovery");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept through published socket");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read health");
        assert!(request.starts_with("GET /api/v1/health HTTP/1.1\r\n"));
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{HEALTH}",
            HEALTH.len()
        )
        .expect("respond through published socket");
    });
    let mut client = DaemonClient::new(endpoint);
    client
        .health()
        .expect("staging cleanup must not invalidate the selected published endpoint");
    server.join().expect("daemon thread");
}

#[cfg(unix)]
#[test]
fn reads_a_framed_health_fixture_without_waiting_for_socket_close() {
    let home = TestHome::new();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        HEALTH.len(),
        HEALTH
    );
    let server =
        serve_raw_response_then_hold(&home.path, response, std::time::Duration::from_secs(1));
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);
    let started = std::time::Instant::now();

    let health = client.health().expect("read complete framed response");

    assert_eq!(health.api_version, PROTOCOL_VERSION);
    assert!(started.elapsed() < std::time::Duration::from_millis(500));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn rejects_bytes_buffered_after_an_ordinary_framed_response() {
    let home = TestHome::new();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}X",
        HEALTH.len(),
        HEALTH
    );
    let server =
        serve_raw_response_then_hold(&home.path, response, std::time::Duration::from_millis(0));
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client
        .health()
        .expect_err("reject a byte after the complete response frame");

    assert!(matches!(
        error,
        ClientError::InvalidHttpResponse(message)
            if message.contains("bytes after") && message.contains("response completed")
    ));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn rejects_a_trailing_byte_queued_with_the_body_after_a_header_only_read() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind test daemon socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make test daemon socket owner-only");
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept client request");
        let mut request = String::new();
        stream
            .read_to_string(&mut request)
            .expect("read client request");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            HEALTH.len()
        )
        .expect("write response headers");
        stream.flush().expect("flush response headers");
        std::thread::sleep(Duration::from_millis(20));
        write!(stream, "{HEALTH}X").expect("write body and trailing byte");
    });
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client
        .health()
        .expect_err("reject a trailing byte queued with a later body read");

    assert!(matches!(
        error,
        ClientError::InvalidHttpResponse(message)
            if message.contains("bytes after") && message.contains("response completed")
    ));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn rejects_chunked_health_responses_when_chunked_framing_is_unsupported() {
    let home = TestHome::new();
    let response =
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n1\r\n{\r\n0\r\n\r\n".to_owned();
    let server =
        serve_raw_response_then_hold(&home.path, response, std::time::Duration::from_millis(0));
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    let error = client.health().expect_err("reject chunked framing");

    assert!(matches!(
        error,
        ClientError::InvalidHttpResponse(message) if message.contains("Transfer-Encoding")
    ));
    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn health_framing_stays_stable_under_parallel_requests() {
    let clients = (0..16)
        .map(|_| {
            std::thread::spawn(|| {
                let home = TestHome::new();
                let server = serve_once(&home.path, 200, HEALTH.to_owned());
                let endpoint =
                    DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
                let mut client = DaemonClient::new(endpoint);

                assert_eq!(
                    client.health().expect("negotiate health").api_version,
                    PROTOCOL_VERSION
                );
                server.join().expect("server thread");
            })
        })
        .collect::<Vec<_>>();

    for client in clients {
        client.join().expect("parallel client");
    }
}

#[cfg(unix)]
#[test]
fn a_failed_renegotiation_blocks_dependent_requests_until_health_succeeds_again() {
    let health_ok = HEALTH.to_owned();
    let mut not_ready: serde_json::Value = serde_json::from_str(HEALTH).expect("parse fixture");
    not_ready["ok"] = serde_json::json!(false);
    let health_not_ready = not_ready.to_string();

    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, health_ok),
            ("/api/v1/health".to_owned(), 200, health_not_ready.clone()),
            // A dependent request must trigger its own revalidation instead
            // of trusting the stale success from the first call; if it does,
            // this third accept() observes another /api/v1/health hit (which
            // also reports not-ready) rather than the kill request below.
            ("/api/v1/health".to_owned(), 200, health_not_ready),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client
        .health()
        .expect("first health negotiates successfully");
    let renegotiation_error = client
        .health()
        .expect_err("second health call reports the daemon is not ready");
    assert!(matches!(renegotiation_error, ClientError::HealthNotReady));

    let dependent_error = client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "session-1".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect_err("a dependent request must not proceed on stale negotiated state");
    assert!(matches!(dependent_error, ClientError::HealthNotReady));

    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn a_disappeared_cached_socket_preserves_the_connect_error_contract() {
    let home = TestHome::new();
    let original = serve_once(&home.path, 200, HEALTH.to_owned());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover original daemon");
    let mut client = DaemonClient::new(endpoint);
    client.health().expect("negotiate original daemon");
    original.join().expect("original daemon thread");
    fs::remove_file(home.path.join("coven.sock")).expect("remove original daemon endpoint");

    let error = client
        .get_json::<serde_json::Value>(unpaginated_sessions_read())
        .expect_err("a disappeared endpoint must fail before request bytes");

    assert!(matches!(
        error,
        ClientError::Io {
            operation: "failed to connect to Coven daemon socket",
            ..
        }
    ));
}

#[cfg(unix)]
#[test]
fn a_mutation_is_not_sent_to_a_replacement_before_that_peer_is_negotiated() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let home = TestHome::new();
    let original = serve_once(&home.path, 200, HEALTH.to_owned());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover original daemon");
    let mut client = DaemonClient::new(endpoint);
    client.health().expect("negotiate original daemon");
    original.join().expect("original daemon thread");

    let socket = home.path.join("coven.sock");
    fs::rename(&socket, home.path.join(".retired-original-socket"))
        .expect("retire original daemon endpoint");
    let replacement = UnixListener::bind(&socket).expect("bind replacement daemon");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make replacement endpoint owner-only");
    let server = std::thread::spawn(move || {
        let (mut first, _) = replacement.accept().expect("accept peer check");
        let mut first_request = String::new();
        first
            .read_to_string(&mut first_request)
            .expect("read peer-check connection");
        if !first_request.is_empty() {
            first
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .expect("finish incorrectly transmitted mutation");
            return vec![first_request];
        }

        let (mut health, _) = replacement.accept().expect("accept replacement health");
        let mut health_request = String::new();
        health
            .read_to_string(&mut health_request)
            .expect("read replacement health");
        let health_response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            HEALTH.len(),
            HEALTH
        );
        health
            .write_all(health_response.as_bytes())
            .expect("write replacement health");

        let (mut mutation, _) = replacement
            .accept()
            .expect("accept mutation after replacement health");
        let mut mutation_request = String::new();
        mutation
            .read_to_string(&mut mutation_request)
            .expect("read negotiated mutation");
        mutation
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .expect("acknowledge negotiated mutation");
        vec![first_request, health_request, mutation_request]
    });

    let error = client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "engine/42".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect_err("cached health must not authorize bytes to a replacement daemon");
    assert!(
        error.to_string().contains("daemon instance changed"),
        "unexpected replacement error: {error}"
    );

    client.health().expect("negotiate replacement daemon");
    client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "engine/42".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect("send only after negotiating the replacement");

    let requests = server.join().expect("replacement daemon thread");
    assert!(requests[0].is_empty(), "mutation leaked before negotiation");
    assert!(requests[1].starts_with("GET /api/v1/health HTTP/1.1\r\n"));
    assert!(requests[2].starts_with("POST /api/v1/sessions/engine/42/kill HTTP/1.1\r\n"));
}

#[cfg(unix)]
#[test]
fn replacement_capabilities_are_enforced_before_mutation_bytes() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    let home = TestHome::new();
    let original = serve_once(&home.path, 200, HEALTH.to_owned());
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover original daemon");
    let mut client = DaemonClient::new(endpoint);
    client.health().expect("negotiate original daemon");
    original.join().expect("original daemon thread");

    let socket = home.path.join("coven.sock");
    fs::rename(&socket, home.path.join(".retired-capability-socket"))
        .expect("retire original daemon endpoint");
    let replacement = UnixListener::bind(&socket).expect("bind replacement daemon");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make replacement endpoint owner-only");
    let replacement_health = health_with_capabilities(serde_json::json!({
        "events": true,
        "eventCursor": "sequence",
        "structuredErrors": true
    }));
    let server = std::thread::spawn(move || {
        let (mut first, _) = replacement.accept().expect("accept peer check");
        let mut first_request = String::new();
        first
            .read_to_string(&mut first_request)
            .expect("read peer-check connection");
        if !first_request.is_empty() {
            first
                .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
                .expect("finish incorrectly transmitted mutation");
            return first_request;
        }

        let (mut health, _) = replacement.accept().expect("accept replacement health");
        let mut health_request = String::new();
        health
            .read_to_string(&mut health_request)
            .expect("read replacement health");
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            replacement_health.len(),
            replacement_health
        );
        health
            .write_all(response.as_bytes())
            .expect("write replacement health");
        let (mut capability_check, _) = replacement
            .accept()
            .expect("accept replacement capability peer check");
        let mut capability_request = String::new();
        capability_check
            .read_to_string(&mut capability_request)
            .expect("read replacement capability peer check");
        if capability_request.is_empty() {
            first_request
        } else {
            capability_request
        }
    });

    client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "session-1".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect_err("replacement must first invalidate cached negotiation");
    client.health().expect("negotiate replacement capabilities");
    let error = client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "session-1".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect_err("missing replacement capability must block mutation");
    assert!(matches!(
        error,
        ClientError::CapabilityUnavailable {
            capability: "sessions"
        }
    ));
    assert!(
        server.join().expect("replacement daemon thread").is_empty(),
        "mutation leaked to replacement before capability enforcement"
    );
}

#[cfg(unix)]
static PROCESS_CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Computes `target` relative to `base` by walking up past the shared
/// prefix, without touching the filesystem.
#[cfg(unix)]
fn relative_path(base: &Path, target: &Path) -> PathBuf {
    let base_components: Vec<_> = base.components().collect();
    let target_components: Vec<_> = target.components().collect();
    let shared = base_components
        .iter()
        .zip(target_components.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let mut relative = PathBuf::new();
    for _ in shared..base_components.len() {
        relative.push("..");
    }
    for component in &target_components[shared..] {
        relative.push(component.as_os_str());
    }
    relative
}

/// Restores the process's working directory on drop, even if the guarded
/// test body panics, so a single failure cannot leave later tests running
/// against the wrong cwd.
#[cfg(unix)]
struct RestoreCwd {
    original: PathBuf,
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(unix)]
impl Drop for RestoreCwd {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.original);
    }
}

#[cfg(unix)]
#[test]
fn discovered_endpoint_is_stable_after_the_process_changes_directory() {
    // Discovery must not store a socket path that is only valid relative to
    // the cwd at discovery time. If it did, a caller changing directories
    // afterwards (e.g. a long-lived CLI process switching working trees)
    // would silently redirect requests to whatever now resolves at that
    // relative path -- potentially a different, unvalidated socket -- rather
    // than the owner-local socket that was actually checked above.
    //
    // This test mutates the process-wide cwd, which is unsafe to do
    // concurrently with other cwd-sensitive tests. Serialize via a
    // process-wide lock and always restore the original cwd through a
    // panic-safe guard. Relative-socket readers must hold this same lock
    // from path construction through the lifecycle request.
    let guard = PROCESS_CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let original_cwd = std::env::current_dir().expect("read current directory");
    let _restore = RestoreCwd {
        original: original_cwd.clone(),
        _guard: guard,
    };

    // Reuse `TestHome`'s collision-safe unique directory allocation (its own
    // pid + atomic counter) instead of inventing a second counter here,
    // which previously raced with concurrently running tests for the same
    // path.
    let home = TestHome::new();
    let relative_home = relative_path(&original_cwd, &home.path);

    let server = serve_once(&home.path, 200, HEALTH.to_string());
    // Discover with a *relative* coven_home: the resulting endpoint must
    // resolve to an absolute socket path immediately rather than one that
    // stays relative to the cwd at this moment.
    let endpoint =
        DaemonEndpoint::discover(&relative_home).expect("discover with a relative coven_home");

    // Move away from the coven_home's parent directory before issuing any
    // request. If the endpoint still held a relative path, this request
    // would resolve through the *new* cwd instead of the socket that was
    // actually validated by `discover`.
    std::env::set_current_dir("/").expect("change the process working directory");

    let mut client = DaemonClient::new(endpoint);
    let health = client
        .health()
        .expect("connect through the pre-resolved absolute socket path after a cwd change");
    assert_eq!(health.api_version, PROTOCOL_VERSION);

    server.join().expect("server thread");
}

#[cfg(unix)]
#[test]
fn symlinked_ancestor_parent_components_connect_to_the_validated_socket() {
    use std::{
        io::{Read, Write},
        os::unix::{
            fs::{symlink, PermissionsExt},
            net::UnixListener,
        },
        sync::{atomic::AtomicBool, Arc},
        time::{Duration, Instant},
    };

    fn serve_until(
        listener: UnixListener,
        body: String,
        stop: Arc<AtomicBool>,
    ) -> std::thread::JoinHandle<bool> {
        listener
            .set_nonblocking(true)
            .expect("configure nonblocking test listener");
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if stop.load(Ordering::Acquire) {
                    return false;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_nonblocking(false)
                            .expect("configure blocking test stream");
                        stream
                            .set_read_timeout(Some(
                                deadline
                                    .saturating_duration_since(Instant::now())
                                    .max(Duration::from_millis(1)),
                            ))
                            .expect("bound client request read");
                        let mut request = String::new();
                        stream
                            .read_to_string(&mut request)
                            .expect("read client request");
                        let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                        stream
                            .write_all(response.as_bytes())
                            .expect("write daemon response");
                        return true;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("accept client request: {error}"),
                }
            }
        })
    }

    let sandbox = TestHome::new();
    let target_parent = sandbox.path.join("t");
    let symlink_target = target_parent.join("p");
    let validated_home = target_parent.join("h");
    let lexically_retargeted_home = sandbox.path.join("h");
    fs::create_dir_all(&symlink_target).expect("create symlink target");
    fs::create_dir_all(&validated_home).expect("create validated Coven home");
    fs::create_dir_all(&lexically_retargeted_home).expect("create retargeted Coven home");
    fs::set_permissions(&validated_home, fs::Permissions::from_mode(0o700))
        .expect("make validated Coven home private");
    fs::set_permissions(
        &lexically_retargeted_home,
        fs::Permissions::from_mode(0o700),
    )
    .expect("make retargeted Coven home private");
    let linked_ancestor = sandbox.path.join("l");
    symlink(&symlink_target, &linked_ancestor).expect("create symlinked ancestor");

    let validated_socket = validated_home.join("coven.sock");
    let validated_listener =
        UnixListener::bind(&validated_socket).expect("bind validated daemon socket");
    fs::set_permissions(&validated_socket, fs::Permissions::from_mode(0o600))
        .expect("make validated daemon socket owner-only");

    let retargeted_socket = lexically_retargeted_home.join("coven.sock");
    let retargeted_listener =
        UnixListener::bind(&retargeted_socket).expect("bind retargeted daemon socket");
    fs::set_permissions(&retargeted_socket, fs::Permissions::from_mode(0o600))
        .expect("make retargeted daemon socket owner-only");

    let stop_servers = Arc::new(AtomicBool::new(false));
    let validated_server = serve_until(
        validated_listener,
        HEALTH.to_owned(),
        Arc::clone(&stop_servers),
    );
    let retargeted_server = serve_until(
        retargeted_listener,
        HEALTH.replace(PROTOCOL_VERSION, "coven.daemon.v2"),
        Arc::clone(&stop_servers),
    );

    let discovered_home = linked_ancestor.join("..").join("h");
    let endpoint = DaemonEndpoint::discover(&discovered_home)
        .expect("discover through a symlinked ancestor followed by parent traversal");
    let mut client = DaemonClient::new(endpoint);
    let health = client.health();
    stop_servers.store(true, Ordering::Release);

    let validated_was_connected = validated_server.join().expect("validated server thread");
    let retargeted_was_connected = retargeted_server.join().expect("retargeted server thread");
    let health = health.expect("connect to the socket whose target was validated");
    assert_eq!(health.api_version, PROTOCOL_VERSION);
    assert!(validated_was_connected);
    assert!(!retargeted_was_connected);
}

#[cfg(unix)]
#[test]
fn negotiates_before_an_empty_dependent_response() {
    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, HEALTH.to_string()),
            (
                "/api/v1/sessions/session-1/kill".to_owned(),
                204,
                String::new(),
            ),
        ],
    );
    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover owner-local socket");
    let mut client = DaemonClient::new(endpoint);

    client
        .post_empty(
            WriteEndpoint::SessionKill {
                session_id: "session-1".to_owned(),
            },
            &serde_json::json!({}),
        )
        .expect("accept empty success response");

    server.join().expect("server thread");
}

fn lifecycle_status(home: &Path) -> LifecycleDaemonStatus {
    LifecycleDaemonStatus {
        pid: std::process::id(),
        started_at: "2026-08-16T12:00:00Z".to_owned(),
        socket: home.join("coven.sock").to_string_lossy().into_owned(),
    }
}

fn lifecycle_health(status: &LifecycleDaemonStatus) -> String {
    serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "covenVersion": "0.1.0",
        "capabilities": {
            "sessions": true,
            "events": true,
            "eventCursor": "sequence",
            "structuredErrors": true
        },
        "daemon": status,
    })
    .to_string()
}

#[test]
fn lifecycle_probe_returns_the_profile_bound_daemon_identity() {
    use std::time::Duration;

    let home = TestHome::new();
    let expected = lifecycle_status(&home.path);
    let server = serve_responses(
        &home.path,
        vec![("/health".to_owned(), 200, lifecycle_health(&expected))],
    );

    let actual = probe_unix_daemon_health(&home.path, Duration::from_secs(1))
        .expect("probe owner-local daemon")
        .expect("health included daemon identity");

    assert_eq!(actual, expected);
    server.join().expect("server thread");
}

#[test]
fn lifecycle_probe_accepts_private_staged_hardlink_publication() {
    assert_staged_lifecycle_binding(false);
}

#[test]
fn lifecycle_probe_rejects_another_hardlink_name_for_the_same_inode() {
    assert_staged_lifecycle_binding(true);
}

fn assert_staged_lifecycle_binding(report_staged_name: bool) {
    use std::{
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let home = TestHome::new();
    let staging = home.path.join(".private");
    fs::create_dir(&staging).expect("create private socket staging directory");
    fs::set_permissions(&staging, fs::Permissions::from_mode(0o700))
        .expect("protect socket staging directory");
    let staged = staging.join("s");
    let published = home.path.join("coven.sock");
    let listener = UnixListener::bind(&staged).expect("bind private staged socket");
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o600)).expect("protect staged socket");
    fs::hard_link(&staged, &published).expect("publish owner-local socket");
    let expected = lifecycle_status(&home.path);
    let mut reported = expected.clone();
    if report_staged_name {
        reported.socket = staged.to_string_lossy().into_owned();
    }
    let server = serve_bound_responses(
        listener,
        vec![("/health".to_owned(), 200, lifecycle_health(&reported))],
    );
    let actual = probe_unix_daemon_health(&home.path, Duration::from_secs(1));
    server.join().expect("server thread");
    if report_staged_name {
        assert!(
            matches!(actual, Err(ClientError::Discovery(_))),
            "same inode must not authorize a different reported profile path: {actual:?}"
        );
    } else {
        assert_eq!(
            actual
                .expect("probe privately published socket")
                .expect("health included daemon identity"),
            expected
        );
    }
}

#[test]
fn lifecycle_probe_rejects_a_forged_pid_from_the_connected_peer() {
    use std::time::Duration;

    let home = TestHome::new();
    let mut forged = lifecycle_status(&home.path);
    forged.pid = if std::process::id() == u32::MAX {
        u32::MAX - 1
    } else {
        std::process::id() + 1
    };
    let server = serve_responses(
        &home.path,
        vec![("/health".to_owned(), 200, lifecycle_health(&forged))],
    );

    let error = probe_unix_daemon_health(&home.path, Duration::from_secs(1))
        .expect_err("health cannot claim a PID other than its connected Unix peer");

    assert!(matches!(
        error,
        ClientError::Discovery(message)
            if message
                == format!(
                    "daemon health reported pid {} but the connected peer pid was {}",
                    forged.pid,
                    std::process::id()
                )
    ));
    server.join().expect("server thread");
}

#[test]
fn lifecycle_probe_accepts_and_canonicalizes_a_relative_same_profile_socket() {
    assert_relative_same_profile_socket(|| {});
}

fn assert_relative_same_profile_socket(before_probe: impl FnOnce()) {
    use std::time::Duration;

    let _cwd_guard = PROCESS_CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = TestHome::new();
    let canonical_socket = fs::canonicalize(home.path.join("coven.sock"))
        .unwrap_or_else(|_| home.path.join("coven.sock"));
    let current_dir = std::env::current_dir().expect("current directory");
    let relative_socket = relative_path(&current_dir, &home.path.join("coven.sock"));
    let mut reported = lifecycle_status(&home.path);
    reported.socket = relative_socket.to_string_lossy().into_owned();
    let server = serve_responses(
        &home.path,
        vec![("/health".to_owned(), 200, lifecycle_health(&reported))],
    );

    before_probe();
    let actual = probe_unix_daemon_health(&home.path, Duration::from_secs(1))
        .expect("probe same-profile relative socket")
        .expect("health included daemon identity");

    assert_eq!(Path::new(&actual.socket), canonical_socket);
    server.join().expect("server thread");
}

#[test]
fn relative_socket_fixture_excludes_a_competing_cwd_change() {
    use std::{ffi::OsStr, process::Command, sync::TryLockError};

    const CHILD_FLAG: &str = "COVEN_TEST_RELATIVE_SOCKET_CWD_INTERLEAVING";
    if std::env::var_os(CHILD_FLAG).as_deref() != Some(OsStr::new("1")) {
        // A deeper cwd than the sibling socket allocator prevents the
        // endpoint-ancestor fallback from masking an intervening cwd change.
        let root = TestHome::new();
        let cwd = root.path.join("cwd/a/b/c");
        let temp = root.path.join("t");
        fs::create_dir_all(&cwd).expect("create isolated working directory");
        fs::create_dir(&temp).expect("create isolated socket allocator");
        let output = Command::new(std::env::current_exe().expect("current test executable"))
            .args([
                "--exact",
                "relative_socket_fixture_excludes_a_competing_cwd_change",
                "--nocapture",
            ])
            .current_dir(&cwd)
            .env("TMPDIR", &temp)
            .env(CHILD_FLAG, "1")
            .output()
            .expect("run isolated cwd interleaving");
        assert!(
            output.status.success(),
            "isolated cwd interleaving failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let competing_cwd = TestHome::new();
    let mut restore = None;
    let mut competitor_blocked = false;
    assert_relative_same_profile_socket(|| match PROCESS_CWD_LOCK.try_lock() {
        Ok(guard) => {
            restore = Some(RestoreCwd {
                original: std::env::current_dir().expect("original cwd"),
                _guard: guard,
            });
            std::env::set_current_dir(&competing_cwd.path)
                .expect("interleave competing cwd change");
        }
        Err(TryLockError::WouldBlock) => competitor_blocked = true,
        Err(TryLockError::Poisoned(error)) => panic!("cwd lock poisoned: {error}"),
    });
    assert!(
        competitor_blocked,
        "the relative socket fixture must exclude a cooperating cwd writer"
    );
}

#[test]
fn lifecycle_probe_rejects_an_existing_cross_profile_socket() {
    use std::{
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let profile_a = TestHome::new();
    let profile_b = TestHome::new();
    let socket_b = profile_b.path.join("coven.sock");
    let _listener_b = UnixListener::bind(&socket_b).expect("bind other-profile socket");
    fs::set_permissions(&socket_b, fs::Permissions::from_mode(0o600))
        .expect("protect other-profile socket");
    let mut redirected = lifecycle_status(&profile_a.path);
    redirected.socket = socket_b.to_string_lossy().into_owned();
    let server = serve_responses(
        &profile_a.path,
        vec![("/health".to_owned(), 200, lifecycle_health(&redirected))],
    );

    let error = probe_unix_daemon_health(&profile_a.path, Duration::from_secs(1))
        .expect_err("reject a health identity for another profile");

    assert!(matches!(error, ClientError::Discovery(_)));
    server.join().expect("server thread");
}

#[test]
fn lifecycle_probe_uses_one_absolute_deadline_for_a_stalled_response() {
    use std::{
        io::Read,
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::mpsc,
        time::Duration,
    };

    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let (accepted_tx, accepted_rx) = mpsc::sync_channel(0);
    let (release_tx, release_rx) = mpsc::sync_channel(0);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept lifecycle probe");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read probe");
        accepted_tx.send(()).expect("report accepted probe");
        release_rx.recv().expect("release stalled probe");
    });
    let home_path = home.path.clone();
    let (result_tx, result_rx) = mpsc::sync_channel(0);
    let client = std::thread::spawn(move || {
        result_tx
            .send(probe_unix_daemon_health(
                &home_path,
                Duration::from_millis(30),
            ))
            .expect("return probe result");
    });

    accepted_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("probe connected");
    let result = result_rx
        .recv_timeout(Duration::from_millis(250))
        .expect("stalled probe respected its deadline");
    assert!(result.is_err(), "stalled probe unexpectedly succeeded");
    release_tx.send(()).expect("release server");
    client.join().expect("client thread");
    server.join().expect("server thread");
}

#[test]
fn lifecycle_probe_rejects_trickling_and_unbounded_responses_quickly() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let status = LifecycleDaemonStatus {
        pid: 42,
        started_at: "2026-08-16T12:00:00Z".to_owned(),
        socket: String::new(),
    };
    let health = lifecycle_health(&status);
    let valid = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{health}",
        health.len()
    )
    .into_bytes();
    let oversized_body = b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n".to_vec();
    let oversized_headers =
        format!("HTTP/1.1 200 OK\r\nX-Fill: {}\r\n", "x".repeat(70 * 1024)).into_bytes();

    for (response, trickle) in [
        (valid, true),
        (oversized_body, false),
        (oversized_headers, false),
    ] {
        let home = TestHome::new();
        let socket = home.path.join("coven.sock");
        let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
            .expect("make lifecycle socket private");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept lifecycle probe");
            let mut request = String::new();
            stream.read_to_string(&mut request).expect("read probe");
            if trickle {
                for byte in response {
                    if stream.write_all(&[byte]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            } else {
                let _ = stream.write_all(&response);
            }
        });

        let started = std::time::Instant::now();
        let result = probe_unix_daemon_health(&home.path, Duration::from_millis(30));
        assert!(result.is_err(), "malformed unbounded response was accepted");
        // The failure mode is an unbounded read, so any finite bound proves
        // the 30ms deadline held. Widened off 250ms because the bound only has
        // to be finite, not tight, and a tight one is pure jitter exposure.
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "response deadline was reset by trickling bytes"
        );
        server.join().expect("server thread");
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn lifecycle_shutdown_distinguishes_external_peer_exit_from_eof() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    const MODE: &str = "COVEN_TEST_SHUTDOWN_PEER";
    if let Ok(mode) = std::env::var(MODE) {
        let home = std::env::current_dir().unwrap();
        let socket = home.join("coven.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
        fs::write(home.join("ready"), []).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = String::new();
        stream.read_to_string(&mut request).unwrap();
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        let body = serde_json::json!({
            "ok": true, "apiVersion": PROTOCOL_VERSION,
            "capabilities": { "structuredErrors": true },
            "daemon": lifecycle_status(&home),
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        drop(stream);
        drop(listener);
        if mode == "hold" {
            // Only the test parent can release this peer, after its shutdown call returns.
            assert_eq!(std::io::stdin().read(&mut [0]).unwrap(), 0);
        }
        return;
    }

    struct Peer(Child);
    impl Drop for Peer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    for (mode, outcome) in [
        ("exit", UnixDaemonShutdown::Exited),
        ("hold", UnixDaemonShutdown::TimedOut),
    ] {
        let home = TestHome::new();
        let mut peer = Peer(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "lifecycle_shutdown_distinguishes_external_peer_exit_from_eof",
                ])
                .current_dir(&home.path)
                .env(MODE, mode)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let ready = home.path.join("ready");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(peer.0.try_wait().unwrap().is_none());
            assert!(Instant::now() < deadline, "peer failed to bind");
            std::thread::sleep(Duration::from_millis(5));
        }
        let expected = LifecycleDaemonStatus {
            pid: peer.0.id(),
            ..lifecycle_status(&home.path)
        };
        let result = shutdown_unix_daemon(&home.path, &expected, Duration::from_secs(1)).unwrap();
        assert_eq!(result, outcome);
        drop(peer.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = peer.0.try_wait().unwrap() {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline, "peer failed to exit");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn lifecycle_shutdown_waits_for_eof_on_the_authenticated_connection() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::mpsc,
        time::Duration,
    };

    let home = TestHome::new();
    let expected = lifecycle_status(&home.path);
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let acknowledged = serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "capabilities": { "structuredErrors": true },
        "daemon": expected,
    })
    .to_string();
    let (ack_tx, ack_rx) = mpsc::sync_channel(0);
    let (release_tx, release_rx) = mpsc::sync_channel(0);
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept shutdown");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            acknowledged.len(),
            acknowledged
        );
        stream
            .write_all(response.as_bytes())
            .expect("acknowledge shutdown");
        ack_tx.send(()).expect("report acknowledgement");
        release_rx.recv().expect("release shutdown connection");
    });
    let expected_for_client = lifecycle_status(&home.path);
    let home_path = home.path.clone();
    let (result_tx, result_rx) = mpsc::sync_channel(0);
    let client = std::thread::spawn(move || {
        result_tx
            .send(shutdown_unix_daemon(
                &home_path,
                &expected_for_client,
                Duration::from_secs(1),
            ))
            .expect("return shutdown result");
    });

    ack_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("shutdown was acknowledged");
    assert!(
        result_rx.recv_timeout(Duration::from_millis(30)).is_err(),
        "client returned before its authenticated connection closed"
    );
    release_tx.send(()).expect("close authenticated connection");
    assert_eq!(
        result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown result")
            .expect("valid shutdown response"),
        UnixDaemonShutdown::Exited
    );
    client.join().expect("client thread");
    server.join().expect("server thread");
}

#[test]
fn lifecycle_shutdown_sends_and_validates_the_canonical_socket_identity() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let _cwd_guard = PROCESS_CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let home = TestHome::new();
    let canonical = lifecycle_status(&home.path);
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");

    let current_dir = std::env::current_dir().expect("current directory");
    let mut aliased = canonical.clone();
    aliased.socket = relative_path(&current_dir, &socket)
        .to_string_lossy()
        .into_owned();
    assert_ne!(aliased.socket, canonical.socket);

    let canonical_for_server = canonical.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept shutdown");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        let (_, body) = request
            .split_once("\r\n\r\n")
            .expect("shutdown request body");
        let body: serde_json::Value =
            serde_json::from_str(body).expect("valid shutdown request JSON");
        assert_eq!(body["daemon"]["socket"], canonical_for_server.socket);

        let acknowledged = serde_json::json!({
            "ok": true,
            "apiVersion": PROTOCOL_VERSION,
            "capabilities": { "structuredErrors": true },
            "daemon": canonical_for_server,
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            acknowledged.len(),
            acknowledged
        )
        .expect("acknowledge canonical shutdown");
    });

    let result = shutdown_unix_daemon(&home.path, &aliased, Duration::from_secs(1))
        .expect("canonicalized shutdown");
    server.join().expect("server thread");

    assert_eq!(result, UnixDaemonShutdown::Exited);
}

#[test]
fn lifecycle_shutdown_rejects_a_buffered_post_response_byte() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let home = TestHome::new();
    let expected = lifecycle_status(&home.path);
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let acknowledged = serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "capabilities": { "structuredErrors": true },
        "daemon": expected,
    })
    .to_string();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept shutdown");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}X",
            acknowledged.len(),
            acknowledged
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response and trailing byte together");
    });

    let error = shutdown_unix_daemon(
        &home.path,
        &lifecycle_status(&home.path),
        Duration::from_secs(1),
    )
    .expect_err("reject a byte after the retained lifecycle response");

    assert!(matches!(
        error,
        ClientError::InvalidHttpResponse(message)
            if message == "daemon sent bytes after its lifecycle response completed"
    ));
    server.join().expect("server thread");
}

#[test]
fn lifecycle_shutdown_validates_a_malformed_404_before_base_fallback() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        sync::mpsc,
        time::Duration,
    };

    let home = TestHome::new();
    let mut expected = lifecycle_status(&home.path);
    expected.pid = std::process::id();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let (completed_tx, completed_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        listener
            .set_nonblocking(true)
            .expect("make shutdown and fallback detection nonblocking");
        let mut client_completed = false;
        let mut accept_until_completed = || loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    // macOS inherits the listener's nonblocking mode; request
                    // reads must still wait for the client's write-side EOF.
                    stream
                        .set_nonblocking(false)
                        .expect("make accepted fixture connection blocking");
                    return Some(stream);
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if client_completed {
                        return None;
                    }
                    // This interval only lets us service requests while waiting
                    // for the explicit completion event. Always check accept
                    // again after completion to drain a queued connection.
                    match completed_rx.recv_timeout(Duration::from_millis(1)) {
                        Ok(()) => client_completed = true,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            panic!("shutdown caller dropped without announcing completion")
                        }
                    }
                }
                Err(error) => panic!("failed accepting shutdown or fallback request: {error}"),
            }
        };
        let Some(mut stream) = accept_until_completed() else {
            return false;
        };
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\nX")
            .expect("write malformed missing-route response");
        drop(stream);

        if let Some(mut fallback) = accept_until_completed() {
            let mut request = String::new();
            fallback
                .read_to_string(&mut request)
                .expect("read fallback request");
            fallback
                .write_all(b"HTTP/1.1 500 Error\r\nContent-Length: 0\r\n\r\n")
                .expect("reject unexpected fallback");
            true
        } else {
            false
        }
    });

    // Framing validation, not shutdown timing, is the contract under test.
    // This is only a hang guard: a descheduled fixture must have ample time to
    // write its response rather than race a one-second caller deadline.
    let result = shutdown_unix_daemon(&home.path, &expected, Duration::from_secs(30));
    let _ = completed_tx.send(());
    let fallback_observed = server.join().expect("server thread");
    let error = result.expect_err("reject malformed 404 framing before fallback");

    assert!(
        matches!(
            &error,
            ClientError::InvalidHttpResponse(message)
                if message == "daemon sent bytes after its lifecycle response completed"
        ),
        "expected trailing-byte rejection, got {error:?}"
    );
    assert!(!fallback_observed, "malformed 404 triggered BASE fallback");
}

#[test]
fn lifecycle_shutdown_never_uses_legacy_fallback_for_non_404_errors() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::{Duration, Instant},
    };

    for status in [400, 401, 403, 405, 429, 500, 503] {
        let home = TestHome::new();
        let expected = lifecycle_status(&home.path);
        let socket = home.path.join("coven.sock");
        let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
            .expect("make lifecycle socket private");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept shutdown");
            let mut request = String::new();
            stream.read_to_string(&mut request).expect("read shutdown");
            assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
            write!(
                stream,
                "HTTP/1.1 {status} Error\r\nContent-Length: 0\r\n\r\n"
            )
            .expect("write rejected shutdown");
            drop(stream);

            listener
                .set_nonblocking(true)
                .expect("make fallback detection nonblocking");
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok(_) => panic!("HTTP {status} incorrectly triggered a legacy health request"),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(error) => panic!("failed checking for a fallback request: {error}"),
                }
            }
        });

        let error = shutdown_unix_daemon(&home.path, &expected, Duration::from_secs(1))
            .expect_err("non-404 shutdown error must be returned");
        assert!(
            matches!(error, ClientError::HttpStatus(actual) if actual == status),
            "unexpected shutdown result for HTTP {status}: {error}"
        );
        server.join().expect("server thread");
    }
}

/// A daemon that accepts a shutdown request, writes its 202 acknowledgement,
/// and then unlinks its own socket path before closing the authenticated
/// connection is exercising a legitimate shutdown sequence: nothing after
/// the pre-send snapshot may re-resolve that pathname against the
/// filesystem, since it may no longer exist by the time validation runs.
/// The stop must still resolve to `Exited`, and the now-unlinked path must
/// be immediately reusable by a freshly started daemon.
#[test]
fn lifecycle_shutdown_succeeds_when_the_daemon_unlinks_its_socket_before_closing() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let home = TestHome::new();
    let expected = lifecycle_status(&home.path);
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let acknowledged = serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "capabilities": { "structuredErrors": true },
        "daemon": expected,
    })
    .to_string();
    let socket_for_server = socket.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept shutdown");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            acknowledged.len(),
            acknowledged
        );
        stream
            .write_all(response.as_bytes())
            .expect("acknowledge shutdown");
        // Legitimate daemon shutdown: unlink the socket path before the
        // authenticated connection is closed, exactly as a real daemon does
        // when it releases its listener ahead of process exit.
        fs::remove_file(&socket_for_server).expect("unlink daemon socket during shutdown");
        drop(stream);
    });

    let result = shutdown_unix_daemon(&home.path, &expected, Duration::from_secs(1))
        .expect("an unlinked-before-close shutdown must not be treated as an error");
    server.join().expect("server thread");

    assert_eq!(result, UnixDaemonShutdown::Exited);
    assert!(
        !socket.exists(),
        "the daemon's unlink of its own socket must not be undone by validation"
    );

    // Stop/restart succeeds: nothing left over from validating the shutdown
    // may block a freshly started daemon from binding the same path.
    let restarted = UnixListener::bind(&socket).expect("restart must reuse the unlinked path");
    drop(restarted);
}

/// If the socket path is rebound to a different daemon before the shutdown
/// request is authenticated, the connected peer's real (kernel-authenticated)
/// identity must still be checked against the caller's expectation, even if
/// a response body claims otherwise. The daemon-echoed acknowledgement body
/// alone is not sufficient: a numeric pid substitution is a hard failure,
/// not a soft identity mismatch, so it must fail closed rather than report a
/// successful stop or silently defer to a fallback path for a peer it never
/// actually expected to reach.
#[test]
fn lifecycle_shutdown_rejects_a_binding_replaced_before_the_request() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::PermissionsExt, net::UnixListener},
        time::Duration,
    };

    let home = TestHome::new();
    let mut expected = lifecycle_status(&home.path);
    // The recorded identity no longer matches the real, kernel-authenticated
    // peer this connection will reach (which, over a Unix socket, is always
    // this test process' own pid): this models the path having been rebound
    // to a different daemon since `expected` was last recorded.
    expected.pid = if std::process::id() == u32::MAX {
        u32::MAX - 1
    } else {
        std::process::id() + 1
    };
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind lifecycle socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .expect("make lifecycle socket private");
    let acknowledged = serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "capabilities": { "structuredErrors": true },
        "daemon": expected,
    })
    .to_string();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept shutdown");
        let mut request = String::new();
        stream.read_to_string(&mut request).expect("read shutdown");
        assert!(request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n"));
        // Even a (misbehaving or confused) peer that echoes back an
        // acknowledgement matching the client's claimed identity must not be
        // trusted over the authenticated connection's real peer identity.
        let response = format!(
            "HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            acknowledged.len(),
            acknowledged
        );
        stream
            .write_all(response.as_bytes())
            .expect("acknowledge mismatched shutdown");
    });

    let error = shutdown_unix_daemon(&home.path, &expected, Duration::from_secs(1)).expect_err(
        "a substituted pid must not be authenticated as the expected daemon, even when the \
         response body claims otherwise",
    );

    assert!(
        matches!(&error, ClientError::Discovery(message) if message.contains("connected peer pid")),
        "unexpected rejection for a replaced binding: {error}"
    );
    server.join().expect("server thread");
}

#[test]
fn diagnostic_deadline_request_negotiates_health_and_retains_peer_binding() {
    let home = TestHome::new();
    let server = serve_responses(
        &home.path,
        vec![
            ("/api/v1/health".to_owned(), 200, HEALTH.to_owned()),
            (
                "/api/v1/internal/mobile/connections".to_owned(),
                200,
                "{\"state\":\"offline\",\"transport\":\"direct\"}".to_owned(),
            ),
        ],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let endpoint = DaemonEndpoint::discover_until(&home.path, deadline).unwrap();
    let mut client = DaemonClient::new(endpoint);
    let response = client
        .request_json_until(
            "POST",
            "/api/v1/internal/mobile/connections",
            Some(&serde_json::json!({"transport":"direct"})),
            deadline,
        )
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&response.body).unwrap()["transport"],
        "direct"
    );
    server.join().unwrap();
}

#[test]
fn expired_diagnostic_deadline_never_opens_the_socket() {
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let home = TestHome::new();
    let socket = home.path.join("coven.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = DaemonEndpoint::discover(&home.path).unwrap();
    let mut client = DaemonClient::new(endpoint);
    let deadline = std::time::Instant::now() - std::time::Duration::from_secs(1);
    let result = client.request_json_until(
        "POST",
        "/api/v1/internal/mobile/connections",
        None,
        deadline,
    );
    assert!(
        matches!(result, Err(ClientError::Io { source, .. }) if source.kind() == std::io::ErrorKind::TimedOut)
    );
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    assert!(
        matches!(DaemonEndpoint::discover_until(home.path.join("absent"), deadline), Err(ClientError::Io { source, .. }) if source.kind() == std::io::ErrorKind::TimedOut)
    );
}

#[test]
fn diagnostic_deadline_request_refuses_a_replaced_daemon_before_sending_body() {
    use std::os::unix::fs::MetadataExt;

    let home = TestHome::new();
    let server = serve_once(&home.path, 200, HEALTH.to_owned());
    let endpoint = DaemonEndpoint::discover(&home.path).unwrap();
    let mut client = DaemonClient::new(endpoint);
    client.health().unwrap();
    server.join().unwrap();
    let socket = home.path.join("coven.sock");
    let retired = home.path.join(".retired");
    // Both fixture servers have this process's credentials. Retain the old
    // inode so Linux cannot recycle it and erase the intended peer change.
    fs::rename(&socket, &retired).expect("retain retired socket identity");
    let original_identity = fs::metadata(&retired).unwrap();
    let server = serve_responses(
        &home.path,
        vec![("<peer-check>".to_owned(), 200, String::new())],
    );
    let replacement_identity = fs::metadata(&socket).unwrap();
    assert_ne!(
        (original_identity.dev(), original_identity.ino()),
        (replacement_identity.dev(), replacement_identity.ino()),
        "replacement fixture must have a distinct socket identity"
    );
    let result = client.request_json_until(
        "POST",
        "/api/v1/internal/mobile/connections",
        Some(&serde_json::json!({"transport":"relay"})),
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    );
    server.join().expect("replacement peer check");
    assert!(
        matches!(&result, Err(ClientError::DaemonInstanceChanged)),
        "unexpected replacement outcome: {result:?}"
    );
}
