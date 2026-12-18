#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use coven_client::{ClientError, DaemonClient, DaemonEndpoint, ReadEndpoint, PROTOCOL_VERSION};

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path =
            PathBuf::from("/tmp").join(format!("cvn-ka-{label}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).expect("create temp home");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).expect("chmod home");
        Self { path }
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn bind_owner_socket(home: &Path) -> UnixListener {
    let socket = home.join("coven.sock");
    let listener = UnixListener::bind(&socket).expect("bind unix socket");
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).expect("chmod socket");
    let status = serde_json::json!({
        "pid": std::process::id(),
        "startedAt": "2026-01-01T00:00:00Z",
        "socket": socket.to_string_lossy(),
    });
    let status_path = home.join("daemon.json");
    fs::write(&status_path, status.to_string()).expect("write daemon.json");
    fs::set_permissions(&status_path, fs::Permissions::from_mode(0o600))
        .expect("chmod daemon.json");
    listener
}

fn health_body() -> String {
    serde_json::json!({
        "ok": true,
        "apiVersion": PROTOCOL_VERSION,
        "covenVersion": "0.1.0",
        "capabilities": {
            "sessions": true,
            "events": true,
            "structuredErrors": true,
            "eventCursor": "sequence"
        }
    })
    .to_string()
}

fn read_one_http_request<R: BufRead>(reader: &mut R) -> Option<(String, bool)> {
    let mut request_line = String::new();
    let bytes = reader.read_line(&mut request_line).ok()?;
    if bytes == 0 {
        return None;
    }
    let mut content_length = 0usize;
    let mut keep_alive = false;
    let mut header = String::new();
    loop {
        header.clear();
        let n = reader.read_line(&mut header).ok()?;
        if n == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.trim().eq_ignore_ascii_case("connection")
                && value
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("keep-alive"))
            {
                keep_alive = true;
            }
        }
    }
    if content_length > 0 {
        let mut body = vec![0_u8; content_length];
        reader.read_exact(&mut body).ok()?;
    }
    Some((request_line, keep_alive))
}

#[test]
fn daemon_client_reuses_one_unix_socket_across_sequential_keep_alive_requests() {
    let home = TempHome::new("reuse");
    let listener = bind_owner_socket(&home.path);
    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_server = Arc::clone(&accepts);

    let server = std::thread::spawn(move || {
        // Accept 1: initial one-shot health negotiation advertising keep-alive.
        let (mut stream, _) = listener.accept().expect("accept health");
        accepts_server.fetch_add(1, Ordering::SeqCst);
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let (line, _) = read_one_http_request(&mut reader).expect("read health");
        assert!(line.starts_with("GET /api/v1/health HTTP/1.1"));
        let body = health_body();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Coven-Keep-Alive: 1\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write health");
        drop(reader);
        drop(stream);

        // Accept 2: persistent keep-alive connection serving 5 sequential reads.
        let (mut stream, _) = listener.accept().expect("accept keep-alive");
        accepts_server.fetch_add(1, Ordering::SeqCst);
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        for expected in 0..5 {
            let (line, keep_alive) = read_one_http_request(&mut reader)
                .unwrap_or_else(|| panic!("missing keep-alive request #{expected}"));
            assert!(line.starts_with("GET /api/v1/sessions HTTP/1.1"));
            assert!(keep_alive, "client must opt into keep-alive");
            let body = "[]";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                body.len()
            )
            .expect("write sessions");
        }
    });

    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover");
    let mut client = DaemonClient::new(endpoint);
    for _ in 0..5 {
        let sessions: Vec<serde_json::Value> = client
            .get_json(ReadEndpoint::Sessions {
                limit: None,
                cursor: None,
                include_archived: false,
            })
            .expect("get sessions");
        assert!(sessions.is_empty());
    }
    drop(client);
    server.join().expect("server exited cleanly");
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        2,
        "1 health accept + 1 reused keep-alive accept for all 5 session requests"
    );
}

#[test]
fn daemon_client_detects_replaced_socket_even_with_cached_keep_alive_stream() {
    let home = TempHome::new("replaced");
    let listener = bind_owner_socket(&home.path);
    let socket_path = home.path.join("coven.sock");
    let (done_tx, done_rx) = std::sync::mpsc::channel();

    let server = std::thread::spawn(move || {
        // Accept 1: health.
        let (mut stream, _) = listener.accept().expect("accept health");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let _ = read_one_http_request(&mut reader).expect("read health");
        let body = health_body();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-Coven-Keep-Alive: 1\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("write health");
        drop(reader);
        drop(stream);

        // Accept 2: first keep-alive request leaves stream open on the server.
        let (mut stream, _) = listener.accept().expect("accept keep-alive");
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let _ = read_one_http_request(&mut reader).expect("read first sessions");
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\n[]"
        )
        .expect("write first sessions");
        let _ = done_rx.recv_timeout(Duration::from_secs(5));
    });

    let endpoint = DaemonEndpoint::discover(&home.path).expect("discover");
    let mut client = DaemonClient::new(endpoint);
    let _: Vec<serde_json::Value> = client
        .get_json(ReadEndpoint::Sessions {
            limit: None,
            cursor: None,
            include_archived: false,
        })
        .expect("first sessions call populates keep-alive stream");

    // Replace the socket file on disk with a new bound Unix socket (new inode).
    fs::remove_file(&socket_path).expect("unlink original socket");
    let _replacement = UnixListener::bind(&socket_path).expect("bind replacement socket");
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))
        .expect("chmod replacement");

    let error = client
        .get_json::<Vec<serde_json::Value>>(ReadEndpoint::Sessions {
            limit: None,
            cursor: None,
            include_archived: false,
        })
        .expect_err("cached keep-alive socket must fail closed when socket inode changes");
    assert!(
        matches!(error, ClientError::DaemonInstanceChanged),
        "expected DaemonInstanceChanged, got: {error}"
    );

    let _ = done_tx.send(());
    server.join().expect("server exited cleanly");
}
