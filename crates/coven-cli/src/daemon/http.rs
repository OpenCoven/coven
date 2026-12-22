use super::*;

/// Strong content tag for a JSON body: a truncated BLAKE3 hash, quoted.
pub(super) fn json_body_etag(body: &str) -> String {
    let hash = blake3::hash(body.as_bytes()).to_hex();
    format!("\"{}\"", &hash.as_str()[..32])
}

/// Whether an `If-None-Match` header names `etag` (a list, a weak prefix, or `*`).
pub(super) fn if_none_match_names(header: &str, etag: &str) -> bool {
    let bare = etag.trim_start_matches("W/");
    header
        .split(',')
        .map(str::trim)
        .any(|candidate| candidate == "*" || candidate.trim_start_matches("W/") == bare)
}

pub(super) fn connection_headers(keep_alive: bool) -> &'static str {
    if keep_alive {
        "Connection: keep-alive\r\nKeep-Alive: timeout=15, max=256"
    } else {
        "Connection: close"
    }
}

pub(super) fn write_not_modified_response<W: Write>(
    write: &mut W,
    etag: &str,
    keep_alive: bool,
) -> Result<()> {
    // No Content-Length on a 304: there it would describe the selected
    // representation (RFC 9110 §8.6).
    let conn = connection_headers(keep_alive);
    let http = format!("HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\n{conn}\r\n\r\n");
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(())
}

/// Conditional GET (#1153). A successful JSON `GET` carries a content `ETag`,
/// and a request whose `If-None-Match` already names it gets a bodiless `304`.
/// Pollers such as Coven Cave's chat list then skip re-downloading and
/// re-parsing an unchanged payload (the session list is ~1.4 MB on a real
/// profile). Every other response is written exactly as before.
#[cfg(test)]
pub(super) fn write_api_response_conditional<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    method: &str,
    if_none_match: Option<&str>,
) -> Result<()> {
    write_api_response_conditional_with_options(
        write,
        response,
        method,
        if_none_match,
        false,
        false,
    )
    .map(|_| ())
}

pub(super) fn write_api_response_conditional_with_options<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    method: &str,
    if_none_match: Option<&str>,
    keep_alive: bool,
    advertise_keep_alive: bool,
) -> Result<Option<String>> {
    if method != "GET"
        || response.status != 200
        || !response.content_type.starts_with("application/json")
    {
        write_api_response_with_keep_alive(write, response, keep_alive)?;
        return Ok(None);
    }
    let etag = json_body_etag(&response.body);
    if if_none_match.is_some_and(|header| if_none_match_names(header, &etag)) {
        write_not_modified_response(write, &etag, keep_alive)?;
        return Ok(Some(etag));
    }
    let conn = connection_headers(keep_alive);
    let advertise = if advertise_keep_alive {
        "X-Coven-Keep-Alive: 1\r\n"
    } else {
        ""
    };
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nETag: {etag}\r\n{advertise}{conn}\r\n\r\n{}",
        response.content_type,
        response.body.len(),
        response.body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(Some(etag))
}

pub(super) fn write_api_response<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
) -> Result<()> {
    write_api_response_with_keep_alive(write, response, false)
}

pub(super) fn write_api_response_with_keep_alive<W: Write>(
    write: &mut W,
    response: &crate::api::ApiResponse,
    keep_alive: bool,
) -> Result<()> {
    let reason = http_reason_phrase(response.status);
    let conn = connection_headers(keep_alive);
    let http = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{conn}\r\n\r\n{}",
        response.status,
        reason,
        response.content_type,
        response.body.len(),
        response.body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write API response")?;
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct LifecycleShutdownRequest {
    pub(super) api_version: String,
    pub(super) daemon: DaemonStatus,
}

pub(super) fn lifecycle_shutdown_response(
    status: Option<&DaemonStatus>,
    body: Option<&str>,
) -> Result<(crate::api::ApiResponse, bool)> {
    let request = match body
        .filter(|body| !body.trim().is_empty())
        .map(serde_json::from_str::<LifecycleShutdownRequest>)
    {
        Some(Ok(request)) => request,
        Some(Err(error)) => {
            return Ok((
                crate::api::api_error(
                    400,
                    "invalid_request",
                    &format!("invalid daemon shutdown request: {error}"),
                    None,
                )?,
                false,
            ))
        }
        None => {
            return Ok((
                crate::api::api_error(
                    400,
                    "invalid_request",
                    "daemon shutdown request body is required",
                    None,
                )?,
                false,
            ))
        }
    };
    let Some(status) = status else {
        return Ok((
            crate::api::api_error(
                409,
                "daemon_identity_mismatch",
                "Daemon identity is unavailable; refusing lifecycle shutdown.",
                None,
            )?,
            false,
        ));
    };
    if request.api_version != crate::api::COVEN_API_NAMED_VERSION || request.daemon != *status {
        return Ok((
            crate::api::api_error(
                409,
                "daemon_identity_mismatch",
                "Daemon identity did not match; refusing lifecycle shutdown.",
                None,
            )?,
            false,
        ));
    }
    Ok((
        crate::api::json_response(
            202,
            &serde_json::json!({
                "ok": true,
                "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                "capabilities": if cfg!(windows) { serde_json::json!({ "structuredErrors": true, "lifecycleShutdown": "observed-workers-v1" }) } else { serde_json::json!({ "structuredErrors": true }) },
                "daemon": status,
            }),
        )?,
        true,
    ))
}

pub(super) fn write_internal_server_error<W: Write>(write: &mut W, message: &str) -> Result<()> {
    let body = serde_json::json!({
        "ok": false,
        "error": {
            "code": "internal_error",
            "message": message,
        },
    })
    .to_string();
    let http = format!(
        "HTTP/1.1 500 Internal Server Error\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 500 response")?;
    Ok(())
}

pub(super) fn write_payload_too_large<W: Write>(write: &mut W, max: usize) -> Result<()> {
    let body = format!(
        "{{\"ok\":false,\"error\":{{\"code\":\"payload_too_large\",\"message\":\"Request body exceeds {max}-byte limit.\"}}}}",
    );
    let http = format!(
        "HTTP/1.1 413 Payload Too Large\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 413 response")?;
    Ok(())
}

pub(super) fn host_is_loopback(host: Option<&str>) -> bool {
    match host {
        Some(h) => is_loopback_host(strip_port(h.trim())),
        None => false,
    }
}

pub(super) fn origin_is_loopback(origin: &str) -> bool {
    match origin.trim().split_once("://") {
        Some((_scheme, rest)) => is_loopback_host(strip_port(rest)),
        None => false,
    }
}

/// Exact (case-insensitive, port-insensitive) match of a request `Host` against
/// the `--allow-host` allowlist. Hostnames are case-insensitive; ports are
/// stripped on both sides. No wildcards — a rebinding attacker must control the
/// exact host the operator vouched for, which they cannot forge over the
/// authenticated transport that fronts it.
pub(super) fn host_in_allowlist(host: Option<&str>, allowed: &[String]) -> bool {
    match host {
        Some(h) => {
            let h = strip_port(h.trim());
            allowed
                .iter()
                .any(|a| strip_port(a.trim()).eq_ignore_ascii_case(h))
        }
        None => false,
    }
}

/// Exact origin check applied to a request `Origin` (`scheme://host[:port]`).
///
/// Browser origins include the scheme and port, so do not reuse the Host guard's
/// port-insensitive hostname comparison here. `--allow-host example.com` trusts
/// only the HTTPS origin for that exact authority (`https://example.com`), while
/// `--allow-host example.com:8443` trusts `https://example.com:8443`.
pub(super) fn origin_in_allowlist(origin: &str, allowed: &[String]) -> bool {
    let Some(normalized_origin) = normalize_https_origin(origin) else {
        return false;
    };
    allowed.iter().any(|allowed_host| {
        normalize_allowed_origin(allowed_host)
            .as_deref()
            .is_some_and(|allowed_origin| allowed_origin.eq_ignore_ascii_case(&normalized_origin))
    })
}

/// An `--allow-host` entry is a bare authority (`host` or `host:port`). Any
/// slash means a scheme or a path was supplied, and the entry never matches:
/// stripping a trailing slash first would let `example.com/` or `https:///`
/// collapse into an authority the documented contract says is rejected.
pub(super) fn normalize_allowed_origin(allowed_host: &str) -> Option<String> {
    let authority = allowed_host.trim();
    if authority.is_empty() || authority.contains('/') {
        return None;
    }
    Some(format!("https://{authority}"))
}

/// A serialized `Origin` header is `scheme://authority` with no trailing slash
/// and no path, so anything else is rejected rather than repaired.
pub(super) fn normalize_https_origin(origin: &str) -> Option<String> {
    let (scheme, authority) = origin.trim().split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") || authority.is_empty() || authority.contains('/') {
        return None;
    }
    Some(format!("https://{authority}"))
}

pub(super) fn strip_port(authority: &str) -> &str {
    if let Some(rest) = authority.strip_prefix('[') {
        // IPv6 literal like [::1]:8080 -> ::1
        return rest.split(']').next().unwrap_or(rest);
    }
    authority.split(':').next().unwrap_or(authority)
}

pub(super) fn is_loopback_host(host: &str) -> bool {
    // Parse as an IP and ask the address itself — never a string prefix. A prefix
    // test like `starts_with("127.")` would also accept attacker hostnames such as
    // `127.evil.com`, defeating the DNS-rebinding guard this function backs.
    if host == "localhost" {
        return true;
    }
    host.parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

pub(super) fn write_forbidden<W: Write>(write: &mut W, reason: &str) -> Result<()> {
    let body =
        format!("{{\"ok\":false,\"error\":{{\"code\":\"forbidden\",\"message\":\"{reason}\"}}}}");
    let http = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    write
        .write_all(http.as_bytes())
        .context("failed to write 403 response")?;
    Ok(())
}

// Accept + serve in one call. Production no longer uses this (the accept loop
// threads each connection via serve_accepted_connection); it remains for tests
// that drive a listener end-to-end, hence cfg(test).
#[cfg(all(unix, test))]
pub fn serve_next_connection(
    listener: &UnixListener,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
) -> Result<()> {
    let (stream, _) = listener
        .accept()
        .context("failed to accept API connection")?;
    serve_accepted_connection(stream, coven_home, status, runtime).map(|_| ())
}

/// Serve a single already-accepted Unix connection. Split out of
/// `serve_next_connection` so the accept loop can hand each connection to its
/// own thread (see `serve_forever`) — accept stays serial and cheap, while the
/// blocking request handling runs off the accept thread.
#[cfg(all(unix, test))]
pub(super) fn serve_accepted_connection(
    stream: UnixStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
) -> Result<Option<UnixStream>> {
    serve_accepted_connection_with_keep_alive(stream, coven_home, status, runtime, &|| {
        !daemon_termination_requested()
    })
}

#[cfg(unix)]
pub(super) fn serve_accepted_connection_with_keep_alive(
    stream: UnixStream,
    coven_home: &Path,
    status: Option<DaemonStatus>,
    runtime: &dyn SessionRuntime,
    can_keep_alive: &dyn Fn() -> bool,
) -> Result<Option<UnixStream>> {
    stream
        .set_nonblocking(false)
        .context("failed to configure accepted Unix API connection")?;
    // Best-effort I/O timeouts so a stalled client doesn't pin the handler
    // thread forever. These are an optimization, not a precondition: on macOS
    // setsockopt(SO_RCVTIMEO) returns EINVAL (os error 22) for some accepted
    // fds (e.g. a peer already half-closed by accept time), and a connection
    // that merely could not have a timeout applied is still serviceable. Making
    // this fatal aborted those connections and flooded the recovery log with
    // "failed to set read timeout" — to a polling client like CovenCave it looked
    // like the daemon constantly dropping. Mirror the named-pipe path, which
    // already sets these best-effort, and serve the request regardless.
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
    let read = stream.try_clone().context("failed to clone Unix stream")?;
    // Apply a body cap even on local Unix sockets: a buggy or hostile local
    // process should not be able to OOM the daemon with a huge payload.
    let configure_stream = || {
        stream
            .set_write_timeout(Some(crate::main_session_events::WRITE_TIMEOUT))
            .context("failed to bound SSE writes")
    };
    let set_read_timeout = |timeout: Option<Duration>| {
        let _ = stream.set_read_timeout(Some(timeout.unwrap_or(SOCKET_IO_TIMEOUT)));
    };
    let outcome = handle_http_stream_with_lifecycle(
        read,
        &stream,
        coven_home,
        status,
        runtime,
        Some(MAX_SOCKET_BODY_BYTES),
        HttpStreamPolicy {
            host_guard: HostGuard::Disabled,
            lifecycle: LifecycleControl::OwnerLocal,
            configure_stream: Some(&configure_stream),
            keep_alive: Some(KeepAliveControl {
                can_keep_alive,
                set_read_timeout: Some(&set_read_timeout),
            }),
        },
    )?;
    Ok((outcome == HttpStreamOutcome::HoldForShutdown).then_some(stream))
}

pub(super) fn http_reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        413 => "Payload Too Large",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "OK",
    }
}

pub(super) fn read_http_request_line<R: BufRead>(reader: &mut R) -> Result<String> {
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .context("failed to read API request line")?;
    if line.is_empty() {
        anyhow::bail!("empty API request");
    }
    Ok(line)
}

pub(super) fn read_next_keep_alive_request_line<R: BufRead>(
    reader: &mut R,
    keep_alive: Option<KeepAliveControl<'_>>,
) -> Result<Option<String>> {
    let Some(control) = keep_alive else {
        return Ok(None);
    };
    let idle_deadline = Instant::now() + KEEP_ALIVE_IDLE_TIMEOUT;
    if let Some(set_timeout) = control.set_read_timeout {
        set_timeout(Some(KEEP_ALIVE_POLL_SLICE));
    }
    let mut line = String::new();
    let result = loop {
        if daemon_termination_requested() {
            break Ok(None);
        }
        match reader.read_line(&mut line) {
            Ok(0) => {
                if line.is_empty() {
                    break Ok(None);
                }
                break Err(anyhow::anyhow!(
                    "truncated API request line on keep-alive connection"
                ));
            }
            Ok(_) => break Ok(Some(line)),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                // Only shed a keep-alive socket under slot pressure once it has
                // actually gone idle for a poll slice, never immediately after
                // promising `Connection: keep-alive` to a pipelined/active peer.
                if !line.is_empty()
                    || Instant::now() >= idle_deadline
                    || !(control.can_keep_alive)()
                {
                    break Ok(None);
                }
            }
            Err(error) => break Err(error).context("failed to read API request line"),
        }
    };
    if let Some(set_timeout) = control.set_read_timeout {
        set_timeout(None);
    }
    result
}

pub(super) struct ParsedHeaders {
    pub(super) content_length: usize,
    pub(super) host: Option<String>,
    pub(super) origin: Option<String>,
    pub(super) if_none_match: Option<String>,
    pub(super) last_event_id: Option<String>,
    pub(super) keep_alive_requested: bool,
    pub(super) connection_close: bool,
}

pub(super) fn read_http_headers<R: BufRead>(reader: &mut R) -> Result<ParsedHeaders> {
    let mut headers = ParsedHeaders {
        content_length: 0,
        host: None,
        origin: None,
        if_none_match: None,
        last_event_id: None,
        keep_alive_requested: false,
        connection_close: false,
    };
    let mut header = String::new();
    loop {
        header.clear();
        let bytes = reader
            .read_line(&mut header)
            .context("failed to read API request header")?;
        if bytes == 0 || header == "\r\n" || header == "\n" {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.trim();
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                headers.content_length = value.parse().context("invalid Content-Length header")?;
            } else if name.eq_ignore_ascii_case("host") {
                headers.host = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("origin") {
                headers.origin = Some(value.to_string());
            } else if name.eq_ignore_ascii_case("connection") {
                for token in value.split(',').map(str::trim) {
                    if token.eq_ignore_ascii_case("keep-alive") {
                        headers.keep_alive_requested = true;
                    } else if token.eq_ignore_ascii_case("close") {
                        headers.connection_close = true;
                    }
                }
            } else if name.eq_ignore_ascii_case("last-event-id") {
                // Repeated cursors are ambiguous; retain a bounded invalid
                // sentinel so the SSE route returns a structured 400.
                headers.last_event_id =
                    Some(if headers.last_event_id.is_some() || value.len() > 19 {
                        "invalid".to_owned()
                    } else {
                        value.to_owned()
                    });
            } else if name.eq_ignore_ascii_case("if-none-match") {
                // Repeated field lines form one comma-separated list (RFC 9110 §5.3).
                headers.if_none_match = Some(match headers.if_none_match.take() {
                    Some(previous) => format!("{previous}, {value}"),
                    None => value.to_string(),
                });
            }
        }
    }
    Ok(headers)
}

pub(super) fn request_line_is_http_1_1(line: &str) -> bool {
    line.split_whitespace().nth(2) == Some("HTTP/1.1")
}

pub(super) fn read_http_body<R: Read>(
    reader: &mut R,
    content_length: usize,
) -> Result<Option<String>> {
    if content_length == 0 {
        return Ok(None);
    }
    let mut bytes = vec![0; content_length];
    reader
        .read_exact(&mut bytes)
        .context("failed to read API request body")?;
    String::from_utf8(bytes)
        .map(Some)
        .context("API request body was not valid UTF-8")
}

pub(super) fn parse_request_line(line: &str) -> Result<(&str, &str)> {
    let mut parts = line.split_whitespace();
    let method = parts.next().context("missing HTTP method")?;
    let path = parts.next().context("missing HTTP path")?;
    Ok((method, path))
}
