use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

use crate::{
    error::DaemonError,
    models::{Health, HealthCapabilities, ReadEndpoint, WriteEndpoint, PROTOCOL_VERSION},
    transport::{self, HttpResponse, PeerIdentity, TransportResponse},
    ClientError, DaemonEndpoint,
};

const HEALTH_PATH: &str = "/api/v1/health";
const RESERVED_SESSION_DETAIL_ROUTE_ERROR: &str =
    "ReadEndpoint::Session id collides with a reserved BASE v1 nested route";

/// A complete, framed daemon response, including non-success HTTP statuses.
#[derive(Debug)]
pub struct DaemonHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl DaemonHttpResponse {
    /// Decode a successful response or return the daemon's structured error.
    pub fn into_json<T: DeserializeOwned>(self) -> Result<T, ClientError> {
        if !(200..300).contains(&self.status) {
            return Err(daemon_error(self.status, self.body)?);
        }
        serde_json::from_slice(&self.body).map_err(ClientError::InvalidJson)
    }
}

pub struct DaemonClient {
    endpoint: DaemonEndpoint,
    negotiated: Option<NegotiatedDaemon>,
}

struct NegotiatedDaemon {
    capabilities: HealthCapabilities,
    peer_identity: PeerIdentity,
}

impl DaemonClient {
    pub fn new(endpoint: DaemonEndpoint) -> Self {
        Self {
            endpoint,
            negotiated: None,
        }
    }

    pub fn health(&mut self) -> Result<Health, ClientError> {
        // Clear any prior negotiation before every attempt: a failure below
        // must never leave `ensure_health` trusting a stale success from an
        // earlier call, which would let dependent requests bypass
        // revalidation against a now-incompatible daemon.
        self.negotiated = None;
        let transport = transport::request(&self.endpoint, "GET", HEALTH_PATH, None)?;
        self.finish_health(transport)
    }

    fn finish_health(&mut self, transport: TransportResponse) -> Result<Health, ClientError> {
        let health: Health = self.decode(transport.response)?;
        if health.api_version != PROTOCOL_VERSION {
            return Err(ClientError::ProtocolVersion {
                expected: PROTOCOL_VERSION,
                actual: health.api_version,
            });
        }
        if !health.capabilities.structured_errors {
            return Err(ClientError::StructuredErrorsUnavailable);
        }
        if !health.ok {
            return Err(ClientError::HealthNotReady);
        }
        self.negotiated = Some(NegotiatedDaemon {
            capabilities: health.capabilities.clone(),
            peer_identity: transport.peer_identity,
        });
        Ok(health)
    }

    /// Send JSON to a v1 route or exact `GET /health`, preserving response bytes.
    ///
    /// Negotiates health and binds the request to that authenticated peer. HTTP
    /// rejections are returned unchanged; transport and identity failures remain
    /// errors and requests are never automatically replayed. Unlike typed methods,
    /// this does not infer route-specific capabilities or validate lifecycle fields.
    pub fn request_json(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<DaemonHttpResponse, ClientError> {
        validate_raw_request(method, path)?;
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(ClientError::InvalidJson)?;
        self.ensure_health()?;
        let response = self.send_bound(method, path, body.as_deref())?;
        Ok(DaemonHttpResponse {
            status: response.status,
            body: response.body,
        })
    }

    /// Like request_json, retaining health negotiation and peer-instance binding,
    /// with one tighter absolute deadline and no automatic retries.
    pub fn request_json_until(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        deadline: std::time::Instant,
    ) -> Result<DaemonHttpResponse, ClientError> {
        validate_raw_request(method, path)?;
        let body = body
            .map(serde_json::to_vec)
            .transpose()
            .map_err(ClientError::InvalidJson)?;
        if self.negotiated.is_none() {
            let health =
                transport::request_until(&self.endpoint, "GET", HEALTH_PATH, None, None, deadline)?;
            self.finish_health(health)?;
        }
        let expected = self
            .negotiated
            .as_ref()
            .ok_or(ClientError::HealthNotReady)?
            .peer_identity
            .clone();
        let response = match transport::request_until(
            &self.endpoint,
            method,
            path,
            body.as_deref(),
            Some(&expected),
            deadline,
        ) {
            Ok(response) => response.response,
            Err(error) => {
                if matches!(error, ClientError::DaemonInstanceChanged) {
                    self.negotiated = None;
                }
                return Err(error);
            }
        };
        Ok(DaemonHttpResponse {
            status: response.status,
            body: response.body,
        })
    }

    pub fn get_json<T: DeserializeOwned>(
        &mut self,
        endpoint: ReadEndpoint,
    ) -> Result<T, ClientError> {
        let path = read_path(&endpoint)?;
        self.ensure_health()?;
        self.require_read_capabilities(&endpoint)?;
        let response = self.send_bound("GET", &path, None)?;
        self.decode(response)
    }

    pub fn post_json<T: DeserializeOwned, B: Serialize>(
        &mut self,
        endpoint: WriteEndpoint,
        body: &B,
    ) -> Result<T, ClientError> {
        self.ensure_health()?;
        self.require_write_capabilities(&endpoint)?;
        let path = write_path(endpoint)?;
        let body = serde_json::to_vec(body).map_err(ClientError::InvalidJson)?;
        let response = self.send_bound("POST", &path, Some(&body))?;
        self.decode(response)
    }

    pub fn post_empty<B: Serialize>(
        &mut self,
        endpoint: WriteEndpoint,
        body: &B,
    ) -> Result<(), ClientError> {
        self.ensure_health()?;
        self.require_write_capabilities(&endpoint)?;
        let path = write_path(endpoint)?;
        let body = serde_json::to_vec(body).map_err(ClientError::InvalidJson)?;
        let response = self.send_bound("POST", &path, Some(&body))?;
        if !(200..300).contains(&response.status) {
            return Err(daemon_error(response.status, response.body)?);
        }
        Ok(())
    }

    /// Read one page in Project ID order. Pass the returned cursor unchanged.
    pub fn list_projects(
        &mut self,
        limit: u16,
        cursor: Option<&str>,
    ) -> Result<crate::projects::ProjectPage, ClientError> {
        if !(1..=100).contains(&limit) {
            return Err(ClientError::InvalidRouteParameter("limit"));
        }
        let mut path = format!("/api/v1/projects?limit={limit}");
        if let Some(cursor) = cursor {
            validate_project_segment(cursor)?;
            path.push_str("&cursor=");
            path.push_str(cursor);
        }
        self.project_request("GET", &path, None)
    }

    pub fn get_project(&mut self, id: &str) -> Result<crate::projects::ProjectRecord, ClientError> {
        validate_project_segment(id)?;
        self.project_request("GET", &format!("/api/v1/projects/{id}"), None)
    }

    /// Resolve a source-tagged reference. An unmapped Cave reference still belongs to Cave.
    pub fn resolve_project(
        &mut self,
        reference: &crate::projects::ProjectRef,
    ) -> Result<Option<crate::projects::ProjectRecord>, ClientError> {
        let body = serde_json::to_vec(reference).map_err(ClientError::InvalidJson)?;
        self.project_request("POST", "/api/v1/projects/lookup", Some(&body))
    }

    fn project_request<T: DeserializeOwned>(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<T, ClientError> {
        self.ensure_health()?;
        let missing = (!self.capabilities()?.projects_v1).then_some("projectsV1");
        self.reject_missing_capability(missing)?;
        let response = self.send_bound(method, path, body)?;
        self.decode(response)
    }

    /// Ask the daemon to resolve a reply reference and return what a client
    /// may show for it.
    ///
    /// The daemon decides; this only renders. A daemon that does not
    /// advertise the contract is never asked, and the statement is presented
    /// as unverified. A refusal and an unknown reference are the same answer
    /// from the daemon and the same presentation here. Any other failure
    /// stays an error, so nothing is ever shown as verified by default.
    pub fn resolve_reply_attribution(
        &mut self,
        request: &Value,
    ) -> Result<crate::attribution::ReplyPresentation, ClientError> {
        use crate::attribution::{present_reply, ReplyPresentation, REPLY_ATTRIBUTION_CONTRACT};

        self.ensure_health()?;
        let supported = self
            .capabilities()?
            .reply_attribution_contracts
            .iter()
            .any(|contract| contract == REPLY_ATTRIBUTION_CONTRACT);
        if !supported {
            return Ok(ReplyPresentation::unsupported_daemon());
        }
        let body = serde_json::to_vec(request).map_err(ClientError::InvalidJson)?;
        let response = self.send_bound("POST", "/api/v1/attribution/resolve", Some(&body))?;
        match self.decode::<Value>(response) {
            Ok(resolution) => Ok(present_reply(&resolution)),
            Err(ClientError::Daemon { status: 404, error })
                if error.code == "attribution_not_found" =>
            {
                Ok(ReplyPresentation::not_found())
            }
            Err(error) => Err(error),
        }
    }

    /// Dispatch one typed host operation after authenticating the local daemon and
    /// negotiating hostSync. A run ticket keeps peer transfer latency off the IPC deadline.
    pub fn host(&mut self, operation: crate::host::HostOperation) -> Result<Value, ClientError> {
        self.host_for_castle("demo", operation)
    }

    /// Run an operation or poll its ticket in the selected Castle.
    pub fn host_for_castle(
        &mut self,
        castle: &str,
        operation: crate::host::HostOperation,
    ) -> Result<Value, ClientError> {
        if castle.is_empty()
            || castle.len() > 63
            || !castle
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        {
            return Err(ClientError::InvalidRouteParameter("castle"));
        }
        use crate::host::HostOperation::*;
        self.ensure_health()?;
        let missing = (!self.capabilities()?.host_sync).then_some("hostSync");
        self.reject_missing_capability(missing)?;
        let (method, action, body) = match operation {
            Init(input) => ("POST", "init", Some(serde_json::to_vec(&input))),
            Connect(input) => ("POST", "connect", Some(serde_json::to_vec(&input))),
            Sync => ("POST", "sync", None),
            Result(run) => ("POST", "result", Some(serde_json::to_vec(&run))),
            Status => ("GET", "status", None),
            Watch => ("POST", "watch", None),
            Resolve(input) => ("POST", "resolve", Some(serde_json::to_vec(&input))),
        };
        let body = body.transpose().map_err(ClientError::InvalidJson)?;
        let path = if castle == "demo" {
            format!("/api/v1/host/{action}")
        } else {
            format!("/api/v1/host/castles/{castle}/{action}")
        };
        let response = self.send_bound(method, &path, body.as_deref())?;
        self.decode(response)
    }

    fn ensure_health(&mut self) -> Result<(), ClientError> {
        if self.negotiated.is_some() {
            Ok(())
        } else {
            self.health().map(|_| ())
        }
    }

    fn require_read_capabilities(&mut self, endpoint: &ReadEndpoint) -> Result<(), ClientError> {
        let missing = {
            let capabilities = self.capabilities()?;
            match endpoint {
                ReadEndpoint::Session { .. } | ReadEndpoint::Sessions { .. } => {
                    (!capabilities.sessions).then_some("sessions")
                }
                ReadEndpoint::Events { after_seq, .. } => {
                    if !capabilities.events {
                        Some("events")
                    } else if after_seq.is_some()
                        && capabilities.event_cursor.as_deref() != Some("sequence")
                    {
                        Some("eventCursor")
                    } else {
                        None
                    }
                }
            }
        };
        self.reject_missing_capability(missing)
    }

    fn require_write_capabilities(&mut self, _endpoint: &WriteEndpoint) -> Result<(), ClientError> {
        let missing = (!self.capabilities()?.sessions).then_some("sessions");
        self.reject_missing_capability(missing)
    }

    fn reject_missing_capability(
        &mut self,
        missing: Option<&'static str>,
    ) -> Result<(), ClientError> {
        let Some(capability) = missing else {
            return Ok(());
        };
        let expected_peer = self
            .negotiated
            .as_ref()
            .ok_or(ClientError::HealthNotReady)?
            .peer_identity
            .clone();
        match transport::verify_peer(&self.endpoint, &expected_peer) {
            Ok(()) => Err(ClientError::CapabilityUnavailable { capability }),
            Err(error) => {
                if matches!(error, ClientError::DaemonInstanceChanged) {
                    self.negotiated = None;
                }
                Err(error)
            }
        }
    }

    fn capabilities(&self) -> Result<&HealthCapabilities, ClientError> {
        self.negotiated
            .as_ref()
            .map(|negotiated| &negotiated.capabilities)
            .ok_or(ClientError::HealthNotReady)
    }

    fn send_bound(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<HttpResponse, ClientError> {
        let expected_peer = self
            .negotiated
            .as_ref()
            .ok_or(ClientError::HealthNotReady)?
            .peer_identity
            .clone();
        match transport::request_bound(&self.endpoint, method, path, body, &expected_peer) {
            Ok(response) => Ok(response.response),
            Err(error) => {
                if matches!(error, ClientError::DaemonInstanceChanged) {
                    self.negotiated = None;
                }
                Err(error)
            }
        }
    }

    fn decode<T: DeserializeOwned>(&self, response: HttpResponse) -> Result<T, ClientError> {
        DaemonHttpResponse {
            status: response.status,
            body: response.body,
        }
        .into_json()
    }
}

fn validate_raw_request(method: &str, path: &str) -> Result<(), ClientError> {
    transport::validate_request_line(method, path)
}

fn daemon_error(status: u16, body: Vec<u8>) -> Result<ClientError, ClientError> {
    let Ok(body) = String::from_utf8(body) else {
        return Ok(ClientError::HttpStatus(status));
    };
    let Ok(value) = serde_json::from_str::<Value>(&body) else {
        return Ok(ClientError::HttpStatus(status));
    };
    let Some(error) = value.get("error") else {
        return Ok(ClientError::HttpStatus(status));
    };
    let Some(code) = error.get("code").and_then(Value::as_str) else {
        return Ok(ClientError::HttpStatus(status));
    };
    let Some(message) = error.get("message").and_then(Value::as_str) else {
        return Ok(ClientError::HttpStatus(status));
    };
    Ok(ClientError::Daemon {
        status,
        error: DaemonError {
            code: code.to_owned(),
            message: message.to_owned(),
            details: error.get("details").cloned().unwrap_or(Value::Null),
        },
    })
}

fn validate_project_segment(value: &str) -> Result<(), ClientError> {
    if value.len() > 256
        || !value.starts_with("project:")
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-'))
    {
        return Err(ClientError::InvalidRouteParameter("projectId"));
    }
    Ok(())
}

fn read_path(endpoint: &ReadEndpoint) -> Result<String, ClientError> {
    match endpoint {
        ReadEndpoint::Session { session_id } => {
            validate_session_path_remainder(session_id)?;
            if session_id_collides_with_reserved_detail_route(session_id) {
                return Err(ClientError::InvalidRouteParameter(
                    RESERVED_SESSION_DETAIL_ROUTE_ERROR,
                ));
            }
            Ok(format!("/api/v1/sessions/{session_id}"))
        }
        ReadEndpoint::Sessions {
            limit,
            cursor,
            include_archived,
        } => {
            let mut path = "/api/v1/sessions".to_owned();
            let mut separator = '?';
            if let Some(limit) = limit {
                path.push_str(&format!("{separator}limit={limit}"));
                separator = '&';
            }
            if let Some(cursor) = cursor {
                validate_session_page_cursor(cursor)?;
                path.push_str(&format!("{separator}cursor={cursor}"));
                separator = '&';
            }
            if *include_archived {
                path.push_str(&format!("{separator}includeArchived=true"));
            }
            Ok(path)
        }
        ReadEndpoint::Events {
            session_id,
            after_seq,
            limit,
        } => {
            validate_session_query_value(session_id)?;
            let mut path = format!("/api/v1/events?sessionId={session_id}");
            if let Some(after_seq) = after_seq {
                path.push_str(&format!("&afterSeq={after_seq}"));
            }
            if let Some(limit) = limit {
                path.push_str(&format!("&limit={limit}"));
            }
            Ok(path)
        }
    }
}

fn session_id_collides_with_reserved_detail_route(session_id: &str) -> bool {
    const RESERVED_SUFFIXES: [&str; 3] = ["events", "log", "handoffs"];

    RESERVED_SUFFIXES.contains(&session_id.rsplit('/').next().unwrap_or_default())
        || session_id.starts_with("artifacts/")
        || session_id.contains("/artifacts/")
}

fn write_path(endpoint: WriteEndpoint) -> Result<String, ClientError> {
    match endpoint {
        WriteEndpoint::Sessions => Ok("/api/v1/sessions".to_owned()),
        WriteEndpoint::SessionInput { session_id } => {
            validate_session_path_remainder(&session_id)?;
            Ok(format!("/api/v1/sessions/{session_id}/input"))
        }
        WriteEndpoint::SessionKill { session_id } => {
            validate_session_path_remainder(&session_id)?;
            Ok(format!("/api/v1/sessions/{session_id}/kill"))
        }
    }
}

fn validate_session_path_remainder(value: &str) -> Result<(), ClientError> {
    validate_session_request_target_data(value)?;
    if value.contains('?') {
        return Err(ClientError::InvalidRouteParameter("session id"));
    }
    Ok(())
}

/// Reject anything that is not the daemon's own session page cursor.
///
/// The daemon issues URL-safe base64 without padding, so a well-formed cursor
/// is already representable verbatim in the inherited raw `v1` query. Checking
/// the alphabet keeps a corrupted or hand-composed value from smuggling `&`,
/// `#`, or whitespace into the request target.
fn validate_session_page_cursor(value: &str) -> Result<(), ClientError> {
    if value.is_empty()
        || !value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
    {
        return Err(ClientError::InvalidRouteParameter(
            "session page cursor is not the daemon's URL-safe base64 cursor",
        ));
    }
    Ok(())
}

fn validate_session_query_value(value: &str) -> Result<(), ClientError> {
    validate_session_request_target_data(value)?;
    if value.contains('&') {
        return Err(ClientError::InvalidRouteParameter(
            "session id is ambiguous in the inherited v1 events query",
        ));
    }
    Ok(())
}

fn validate_session_request_target_data(value: &str) -> Result<(), ClientError> {
    if value.is_empty()
        || value
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ClientError::InvalidRouteParameter("session id"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{read_path, validate_raw_request, write_path, RESERVED_SESSION_DETAIL_ROUTE_ERROR};
    use crate::models::{ReadEndpoint, WriteEndpoint};
    use crate::ClientError;

    #[test]
    fn session_routes_preserve_the_v1_raw_remainder() {
        let cases = [
            ("engine/42", "engine/42"),
            ("engine:42", "engine:42"),
            (r"engine\42", r"engine\42"),
            ("engine%3A42", "engine%3A42"),
            ("engine%2F42", "engine%2F42"),
            (".", "."),
            ("..", ".."),
        ];

        for (session_id, raw) in cases {
            assert_eq!(
                read_path(&ReadEndpoint::Session {
                    session_id: session_id.to_owned(),
                })
                .expect("contract-valid external session id"),
                format!("/api/v1/sessions/{raw}")
            );
            assert_eq!(
                write_path(WriteEndpoint::SessionInput {
                    session_id: session_id.to_owned(),
                })
                .expect("contract-valid external session id"),
                format!("/api/v1/sessions/{raw}/input")
            );
        }
    }

    #[test]
    fn session_listing_selects_the_inherited_shape_it_is_asked_for() {
        let cases = [
            (None, None, false, "/api/v1/sessions"),
            (Some(50), None, false, "/api/v1/sessions?limit=50"),
            (
                None,
                Some("Y3Vyc29y"),
                false,
                "/api/v1/sessions?cursor=Y3Vyc29y",
            ),
            (None, None, true, "/api/v1/sessions?includeArchived=true"),
            (
                Some(50),
                Some("Y3Vyc29y"),
                true,
                "/api/v1/sessions?limit=50&cursor=Y3Vyc29y&includeArchived=true",
            ),
            (
                None,
                Some("Y3Vyc29y"),
                true,
                "/api/v1/sessions?cursor=Y3Vyc29y&includeArchived=true",
            ),
            (
                Some(50),
                None,
                true,
                "/api/v1/sessions?limit=50&includeArchived=true",
            ),
        ];

        for (limit, cursor, include_archived, expected) in cases {
            assert_eq!(
                read_path(&ReadEndpoint::Sessions {
                    limit,
                    cursor: cursor.map(str::to_owned),
                    include_archived,
                })
                .expect("contract-valid session listing"),
                expected
            );
        }
    }

    #[test]
    fn session_listing_rejects_a_cursor_outside_the_daemon_alphabet() {
        for cursor in [
            "",
            "cursor value",
            "cursor&limit=999",
            "cursor#fragment",
            "cursor?other=route",
            "Y3Vyc29y=",
            "cursor/slash",
            "cursor+plus",
            "cursor\nnewline",
        ] {
            let error = read_path(&ReadEndpoint::Sessions {
                limit: None,
                cursor: Some(cursor.to_owned()),
                include_archived: false,
            })
            .expect_err("unsafe session page cursor was accepted");

            assert!(
                matches!(error, ClientError::InvalidRouteParameter(_)),
                "unexpected error for {cursor:?}: {error}"
            );
        }
    }

    #[test]
    fn raw_requests_reject_non_origin_form_targets_before_io() {
        for path in [
            "http://evil.example/api/v1/health",
            "https://evil.example/api/v1/sessions",
            "//evil.example/api/v1/health",
            "//evil.example/health",
        ] {
            let error =
                validate_raw_request("GET", path).expect_err("non-origin-form target was accepted");
            assert!(
                matches!(
                    error,
                    ClientError::InvalidRouteParameter("HTTP request target")
                ),
                "unexpected error for {path:?}: {error}"
            );
        }
    }

    #[test]
    fn events_query_preserves_representable_v1_bytes() {
        assert_eq!(
            read_path(&ReadEndpoint::Events {
                session_id: "engine/42%2Fraw+value?literal".to_owned(),
                after_seq: Some(7),
                limit: Some(10),
            })
            .expect("representable raw v1 query value"),
            "/api/v1/events?sessionId=engine/42%2Fraw+value?literal&afterSeq=7&limit=10"
        );
    }

    #[test]
    fn session_routes_reject_only_bytes_the_inherited_wire_cannot_represent() {
        for session_id in ["", "engine 42", "engine\n42", "engine?other=route"] {
            assert!(
                read_path(&ReadEndpoint::Session {
                    session_id: session_id.to_owned(),
                })
                .is_err(),
                "unsafe session id was accepted: {session_id:?}"
            );
            assert!(
                write_path(WriteEndpoint::SessionKill {
                    session_id: session_id.to_owned(),
                })
                .is_err(),
                "unsafe session id was accepted: {session_id:?}"
            );
        }

        assert!(
            read_path(&ReadEndpoint::Events {
                session_id: "engine&limit=999".to_owned(),
                after_seq: None,
                limit: None,
            })
            .is_err(),
            "the raw v1 query grammar cannot represent ampersands in sessionId"
        );
    }

    #[test]
    fn session_detail_rejects_every_reserved_root_and_nested_collision() {
        for session_id in [
            "events",
            "engine/events",
            "/events",
            "log",
            "engine/log",
            "/log",
            "handoffs",
            "engine/handoffs",
            "/handoffs",
            "artifacts/item",
            "artifacts/",
            "engine/artifacts/item",
            "engine/artifacts/",
            "/artifacts/item",
        ] {
            let error = read_path(&ReadEndpoint::Session {
                session_id: session_id.to_owned(),
            })
            .expect_err("reserved BASE nested route must not become a detail endpoint");

            assert!(
                matches!(
                    error,
                    ClientError::InvalidRouteParameter(message)
                        if message == RESERVED_SESSION_DETAIL_ROUTE_ERROR
                ),
                "unexpected error for {session_id:?}: {error}"
            );
        }
    }

    #[test]
    fn session_detail_accepts_reserved_route_near_misses_and_method_only_actions() {
        for session_id in [
            "event",
            "events/item",
            "engine/events/item",
            "logs",
            "log/item",
            "engine/log/item",
            "handoff",
            "handoffs/item",
            "engine/handoffs/item",
            "artifacts",
            "engine/artifacts",
            "artifact/item",
            "artifacts-item/child",
            "input",
            "engine/input",
            "kill",
            "engine/kill",
            "complete",
            "engine/complete",
            "claim",
            "engine/claim",
            "ack",
            "engine/ack",
            "continuations",
            "engine/continuations",
            "external",
        ] {
            assert_eq!(
                read_path(&ReadEndpoint::Session {
                    session_id: session_id.to_owned(),
                })
                .expect("near-miss remains a reachable BASE detail route"),
                format!("/api/v1/sessions/{session_id}"),
                "unexpected path for {session_id:?}"
            );
        }
    }
}
