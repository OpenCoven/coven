//! `/api/v1/attribution/*` routes for contract `coven.reply_attribution.v1`
//! (coven#1962).
//!
//! A reference names one reply: the durable conversation, the session, the
//! reply event, the request it answers, the author binding and a digest of
//! the stored text. The daemon mints references and is the only party that
//! can turn one into a verified statement. A reference is not a capability:
//! every request is checked against the caller's authority and against the
//! daemon's own `event_attributions` evidence, and nothing a client puts in
//! a reference is trusted.
//!
//! Access is the transport authority, the only access control the daemon
//! has today. A refused caller and a reference that matches nothing get the
//! same `404 attribution_not_found` body, so a refusal reveals nothing about
//! the conversation it protects.
//!
//! The author is the launch-time binding of the session that produced the
//! reply: familiar id, harness and the digest of the stored execution
//! binding. That is execution evidence, not principal authentication, which
//! belongs to coven#1237.

use std::path::Path;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

use crate::{
    api::{store_path, SessionRuntime},
    api_response::{api_error, json_response, ApiResponse},
    automations::contract::sha256_digest,
    reply_attribution::{self, EventAttribution, EventRole, CONTRACT},
    request_authority::RequestAuthority,
    store::{self, SessionRecord},
};

const MAX_BODY_BYTES: usize = 65_536;
const REPLIES_PREFIX: &str = "/attribution/replies/";

/// The launch-time author of a session, as the daemon recorded it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct AuthorBinding {
    #[serde(deserialize_with = "required_nullable")]
    familiar_id: Option<String>,
    harness: String,
    binding_digest: String,
}

/// The request a reply answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum RequestRef {
    /// An `input` event of the same session.
    Input { event_id: String, digest: String },
    /// The prompt the session was launched with.
    Launch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Reference {
    profile: String,
    /// `null` for a session that belongs to no durable conversation.
    #[serde(deserialize_with = "required_nullable")]
    conversation_id: Option<String>,
    session_id: String,
    reply_event_id: String,
    request: RequestRef,
    author: AuthorBinding,
    content_digest: String,
}

fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Every field of the reference matches the daemon's evidence.
    Verified,
    /// The daemon has evidence and the reference disagrees with it.
    Unverified,
    /// The event predates attribution. Readable, never verified.
    Legacy,
    /// The evidence exists and the event text was pruned.
    Unavailable,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Unverified => "unverified",
            Self::Legacy => "legacy",
            Self::Unavailable => "unavailable",
        }
    }
}

struct StoredEvent {
    seq: i64,
    session_id: String,
    payload_json: String,
}

/// What the daemon can say about one reference.
struct Resolution {
    state: State,
    reasons: Vec<&'static str>,
    session_id: String,
    /// The daemon's own record. Absent for a legacy event, which carries no
    /// attribution claim at all.
    evidence: Option<Evidence>,
    event: Option<StoredEvent>,
}

struct Evidence {
    conversation_id: Option<String>,
    author: AuthorBinding,
    request: RequestRef,
}

fn not_found() -> Result<ApiResponse> {
    // One body for a refused caller and for a reference that matches
    // nothing. It must never echo an id from the request.
    api_error(
        404,
        "attribution_not_found",
        "No attributable reply matches this request.",
        None,
    )
}

fn invalid_request(message: &str) -> Result<ApiResponse> {
    api_error(400, "invalid_request", message, None)
}

pub(crate) fn author_binding(session: &SessionRecord) -> Result<AuthorBinding> {
    let binding_digest = sha256_digest(&json!({
        "familiarId": session.familiar_id,
        "harness": session.harness,
        "executionBinding": session.execution_binding,
    }))
    .context("failed to digest the session author binding")?;
    Ok(AuthorBinding {
        familiar_id: session.familiar_id.clone(),
        harness: session.harness.clone(),
        binding_digest,
    })
}

/// The raw stored row. The digest is over these bytes, so this read must not
/// pass through any read-time redaction.
fn load_event(conn: &Connection, event_id: &str) -> Result<Option<StoredEvent>> {
    conn.query_row(
        "SELECT rowid, session_id, payload_json FROM events WHERE id = ?1",
        params![event_id],
        |row| {
            Ok(StoredEvent {
                seq: row.get(0)?,
                session_id: row.get(1)?,
                payload_json: row.get(2)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read event {event_id}"))
}

fn daemon_request(conn: &Connection, attribution: &EventAttribution) -> Result<RequestRef> {
    let Some(event_id) = attribution.request_event_id.as_deref() else {
        return Ok(RequestRef::Launch);
    };
    let request = reply_attribution::get_event_attribution(conn, event_id)?
        .with_context(|| format!("request event {event_id} has no attribution record"))?;
    Ok(RequestRef::Input {
        event_id: event_id.to_string(),
        digest: request.content_digest,
    })
}

fn evidence_for(
    conn: &Connection,
    attribution: &EventAttribution,
) -> Result<(SessionRecord, Evidence)> {
    let session = store::get_session(conn, &attribution.session_id)?
        .context("attribution record outlived its session")?;
    let evidence = Evidence {
        conversation_id: session.conversation_id.clone(),
        author: author_binding(&session)?,
        request: daemon_request(conn, attribution)?,
    };
    Ok((session, evidence))
}

/// Compare a reference with the daemon's evidence. `None` means nothing in
/// the store matches the reply event at all.
fn resolve_reference(conn: &Connection, reference: &Reference) -> Result<Option<Resolution>> {
    let attribution = reply_attribution::get_event_attribution(conn, &reference.reply_event_id)?;
    let event = load_event(conn, &reference.reply_event_id)?;
    let Some(attribution) = attribution else {
        // An older daemon wrote this event. It stays readable and nothing
        // about it is verified, whatever the reference claims.
        return Ok(event.map(|event| Resolution {
            state: State::Legacy,
            reasons: vec!["no_attribution_record"],
            session_id: event.session_id.clone(),
            evidence: None,
            event: Some(event),
        }));
    };
    let (_session, evidence) = evidence_for(conn, &attribution)?;

    let mut reasons = Vec::new();
    if reference.profile != CONTRACT {
        reasons.push("unsupported_profile");
    }
    if !matches!(attribution.role, EventRole::Reply | EventRole::Summary) {
        reasons.push("not_a_reply");
    }
    if reference.session_id != attribution.session_id {
        reasons.push("session_mismatch");
    }
    if reference.conversation_id != evidence.conversation_id {
        reasons.push("conversation_mismatch");
    }
    if reference.author != evidence.author {
        reasons.push("author_mismatch");
    }
    if reference.request != evidence.request {
        reasons.push("request_mismatch");
    }
    if reference.content_digest != attribution.content_digest {
        reasons.push("content_mismatch");
    }
    if let Some(event) = event.as_ref() {
        if reply_attribution::content_digest(&event.payload_json) != attribution.content_digest {
            reasons.push("stored_content_changed");
        }
    }
    let state = if !reasons.is_empty() {
        State::Unverified
    } else if event.is_none() {
        reasons.push("history_unavailable");
        State::Unavailable
    } else {
        State::Verified
    };
    Ok(Some(Resolution {
        state,
        reasons,
        session_id: attribution.session_id,
        evidence: Some(evidence),
        event,
    }))
}

/// Build the daemon's own reference for one event. `None` when the event is
/// unknown or plays no citable part in an exchange.
fn mint_reference(
    conn: &Connection,
    event_id: &str,
) -> Result<Option<(Option<Reference>, Resolution)>> {
    let Some(attribution) = reply_attribution::get_event_attribution(conn, event_id)? else {
        return Ok(load_event(conn, event_id)?.map(|event| {
            (
                None,
                Resolution {
                    state: State::Legacy,
                    reasons: vec!["no_attribution_record"],
                    session_id: event.session_id.clone(),
                    evidence: None,
                    event: Some(event),
                },
            )
        }));
    };
    if !matches!(attribution.role, EventRole::Reply | EventRole::Summary) {
        return Ok(None);
    }
    let (_session, evidence) = evidence_for(conn, &attribution)?;
    let reference = Reference {
        profile: CONTRACT.to_string(),
        conversation_id: evidence.conversation_id,
        session_id: attribution.session_id,
        reply_event_id: attribution.event_id,
        request: evidence.request,
        author: evidence.author,
        content_digest: attribution.content_digest,
    };
    let resolution = resolve_reference(conn, &reference)?
        .context("a reference minted from an attribution record did not resolve")?;
    Ok(Some((Some(reference), resolution)))
}

fn resolution_json(conn: &Connection, resolution: &Resolution) -> Result<Value> {
    let mut body = json!({
        "contract": CONTRACT,
        "state": resolution.state.as_str(),
        "reasons": resolution.reasons,
        "sessionId": resolution.session_id,
    });
    if let Some(evidence) = resolution.evidence.as_ref() {
        body["conversationId"] = json!(evidence.conversation_id);
        body["author"] = serde_json::to_value(&evidence.author)?;
        body["request"] = serde_json::to_value(&evidence.request)?;
    }
    if let Some(event) = resolution.event.as_ref() {
        // The ordinary event read, so a caller sees exactly what
        // `/sessions/:id/events` would show, read-time redaction included.
        if let Some(record) = store::get_event_by_seq(conn, &event.session_id, event.seq)? {
            let payload = serde_json::from_str::<Value>(&record.payload_json)
                .unwrap_or(Value::String(record.payload_json));
            body["reply"] = json!({
                "eventId": record.id,
                "seq": record.seq,
                "kind": record.kind,
                "createdAt": record.created_at,
                "payload": payload,
            });
        }
    }
    Ok(body)
}

fn mint(coven_home: &Path, event_id: &str) -> Result<ApiResponse> {
    let conn = store::open_store(&store_path(coven_home))?;
    let Some((reference, resolution)) = mint_reference(&conn, event_id)? else {
        return not_found();
    };
    let mut body = resolution_json(&conn, &resolution)?;
    body["reference"] = serde_json::to_value(&reference)?;
    json_response(200, &body)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveRequest {
    reference: Reference,
}

fn parse_body<T: for<'de> Deserialize<'de>>(body: Option<&str>) -> std::result::Result<T, String> {
    let body = body.map(str::trim).unwrap_or_default();
    if body.is_empty() {
        return Err("request body must be a JSON object".to_string());
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(format!("request body exceeds {MAX_BODY_BYTES} bytes"));
    }
    serde_json::from_str(body).map_err(|error| format!("invalid attribution request: {error}"))
}

fn resolve(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let request: ResolveRequest = match parse_body(body) {
        Ok(request) => request,
        Err(message) => return invalid_request(&message),
    };
    let conn = store::open_store(&store_path(coven_home))?;
    let Some(resolution) = resolve_reference(&conn, &request.reference)? else {
        return not_found();
    };
    json_response(200, &resolution_json(&conn, &resolution)?)
}

/// Entry for every `/attribution/*` request, already behind the API version
/// gate. The access check comes first, before the body is parsed or the
/// store is opened.
pub(crate) fn route(
    coven_home: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    _runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    if !authority.allows_reply_attribution() {
        return not_found();
    }
    match (method, path) {
        ("GET", path) if path.starts_with(REPLIES_PREFIX) => {
            mint(coven_home, path.trim_start_matches(REPLIES_PREFIX))
        }
        ("POST", "/attribution/resolve") => resolve(coven_home, body),
        _ => api_error(404, "not_found", "Route not found.", None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::EventRecord;

    const OWNER: RequestAuthority = RequestAuthority::OwnerLocalIpc;
    const TCP: RequestAuthority = RequestAuthority::Tcp;

    struct Home {
        dir: tempfile::TempDir,
        conn: Connection,
    }

    fn session(id: &str, conversation: Option<&str>, familiar: &str) -> SessionRecord {
        SessionRecord {
            id: id.to_string(),
            project_root: "/repo".to_string(),
            harness: "claude".to_string(),
            title: id.to_string(),
            status: "running".to_string(),
            exit_code: None,
            archived_at: None,
            created_at: "2026-12-09T00:00:00Z".to_string(),
            updated_at: "2026-12-09T00:00:00Z".to_string(),
            conversation_id: conversation.map(str::to_string),
            familiar_id: Some(familiar.to_string()),
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    fn add(home: &Home, id: &str, session_id: &str, kind: &str, payload: &str) {
        store::insert_event(
            &home.conn,
            &EventRecord {
                seq: 0,
                id: id.to_string(),
                session_id: session_id.to_string(),
                kind: kind.to_string(),
                payload_json: payload.to_string(),
                created_at: "2026-12-09T00:00:01Z".to_string(),
            },
        )
        .unwrap();
    }

    /// One conversation: a request, a reply, a second request and reply.
    fn home() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let conn = store::open_store(&store_path(dir.path())).unwrap();
        let home = Home { dir, conn };
        store::insert_session(&home.conn, &session("s-1", Some("conv-1"), "nova")).unwrap();
        add(
            &home,
            "ask-1",
            "s-1",
            "input",
            r#"{"data":"what is the plan?"}"#,
        );
        add(
            &home,
            "reply-1",
            "s-1",
            "output",
            r#"{"data":"ship on Friday"}"#,
        );
        add(
            &home,
            "ask-2",
            "s-1",
            "input",
            r#"{"data":"and after that?"}"#,
        );
        add(&home, "reply-2", "s-1", "output", r#"{"data":"rest"}"#);
        home
    }

    fn call(
        home: &Home,
        authority: RequestAuthority,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        let body = body.map(Value::to_string);
        let response = crate::api::handle_request_with_runtime_and_authority(
            method,
            path,
            home.dir.path(),
            None,
            body.as_deref(),
            &crate::api::NoopSessionRuntime,
            authority,
        )
        .unwrap();
        (
            response.status,
            serde_json::from_str(&response.body).unwrap(),
        )
    }

    fn minted(home: &Home, event_id: &str) -> Value {
        let (status, body) = call(
            home,
            OWNER,
            "GET",
            &format!("/api/v1/attribution/replies/{event_id}"),
            None,
        );
        assert_eq!(status, 200, "{body}");
        body
    }

    fn resolved(home: &Home, reference: &Value) -> Value {
        let (status, body) = call(
            home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": reference })),
        );
        assert_eq!(status, 200, "{body}");
        body
    }

    #[test]
    fn the_owner_mints_a_reference_that_binds_conversation_reply_request_and_author() {
        let home = home();
        let body = minted(&home, "reply-2");
        let reference = &body["reference"];

        assert_eq!(body["state"], "verified");
        assert_eq!(body["reasons"], json!([]));
        assert_eq!(reference["profile"], CONTRACT);
        assert_eq!(reference["conversationId"], "conv-1");
        assert_eq!(reference["sessionId"], "s-1");
        assert_eq!(reference["replyEventId"], "reply-2");
        assert_eq!(reference["request"]["kind"], "input");
        assert_eq!(reference["request"]["eventId"], "ask-2");
        assert_eq!(reference["author"]["familiarId"], "nova");
        assert_eq!(reference["author"]["harness"], "claude");
        for digest in [
            &reference["contentDigest"],
            &reference["request"]["digest"],
            &reference["author"]["bindingDigest"],
        ] {
            assert_eq!(digest.as_str().map(str::len), Some(64), "{reference}");
        }
        assert_eq!(body["reply"]["payload"]["data"], "rest");
    }

    #[test]
    fn a_minted_reference_resolves_as_verified_with_the_exact_reply() {
        let home = home();
        let reference = minted(&home, "reply-1")["reference"].clone();

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "verified");
        assert_eq!(body["reasons"], json!([]));
        assert_eq!(body["conversationId"], "conv-1");
        assert_eq!(body["author"], reference["author"]);
        assert_eq!(body["request"], reference["request"]);
        assert_eq!(body["reply"]["eventId"], "reply-1");
        assert_eq!(body["reply"]["payload"]["data"], "ship on Friday");
    }

    #[test]
    fn a_refused_caller_and_an_unknown_reference_get_the_same_answer() {
        let home = home();
        let reference = minted(&home, "reply-1")["reference"].clone();
        let mut unknown = reference.clone();
        unknown["replyEventId"] = json!("no-such-event");

        let refused_mint = call(
            &home,
            TCP,
            "GET",
            "/api/v1/attribution/replies/reply-1",
            None,
        );
        let unknown_mint = call(
            &home,
            OWNER,
            "GET",
            "/api/v1/attribution/replies/nope",
            None,
        );
        let refused_resolve = call(
            &home,
            TCP,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": reference })),
        );
        let unknown_resolve = call(
            &home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": unknown })),
        );
        let refused_garbage = call(
            &home,
            TCP,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "anything": true })),
        );

        assert_eq!(refused_mint.0, 404);
        assert_eq!(refused_mint.1["error"]["code"], "attribution_not_found");
        for other in [
            &unknown_mint,
            &refused_resolve,
            &unknown_resolve,
            &refused_garbage,
        ] {
            assert_eq!(other, &refused_mint);
        }
        let text = refused_mint.1.to_string();
        for secret in ["reply-1", "s-1", "conv-1", "nova"] {
            assert!(!text.contains(secret), "refusal leaked {secret}: {text}");
        }
    }

    #[test]
    fn a_copied_citation_pointing_at_different_text_is_not_verified() {
        let home = home();
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        // The citation of reply-1 pasted over reply-2's text.
        reference["replyEventId"] = json!("reply-2");

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified");
        let reasons = body["reasons"].as_array().unwrap();
        assert!(reasons.contains(&json!("content_mismatch")), "{body}");
        // The daemon still shows what it actually holds for that event.
        assert_eq!(body["reply"]["payload"]["data"], "rest");
    }

    #[test]
    fn a_mismatched_author_is_not_verified() {
        let home = home();
        store::insert_session(&home.conn, &session("s-2", Some("conv-2"), "echo")).unwrap();
        add(&home, "echo-reply", "s-2", "output", r#"{"data":"hi"}"#);
        let other_author = minted(&home, "echo-reply")["reference"]["author"].clone();

        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["author"] = other_author;
        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified");
        assert_eq!(body["reasons"], json!(["author_mismatch"]));
        // The response names the author the daemon recorded, not the claim.
        assert_eq!(body["author"]["familiarId"], "nova");

        // A display name alone changes nothing either: same digest, new name.
        let mut renamed = minted(&home, "reply-1")["reference"].clone();
        renamed["author"]["familiarId"] = json!("echo");
        assert_eq!(
            resolved(&home, &renamed)["reasons"],
            json!(["author_mismatch"])
        );
    }

    #[test]
    fn a_mismatched_parent_is_not_verified() {
        let home = home();
        let first = minted(&home, "reply-1")["reference"].clone();

        let mut wrong_request = minted(&home, "reply-2")["reference"].clone();
        wrong_request["request"] = first["request"].clone();
        let body = resolved(&home, &wrong_request);
        assert_eq!(body["state"], "unverified");
        assert_eq!(body["reasons"], json!(["request_mismatch"]));
        assert_eq!(body["request"]["eventId"], "ask-2");

        let mut launch = minted(&home, "reply-2")["reference"].clone();
        launch["request"] = json!({ "kind": "launch" });
        assert_eq!(
            resolved(&home, &launch)["reasons"],
            json!(["request_mismatch"])
        );

        let mut wrong_session = minted(&home, "reply-2")["reference"].clone();
        wrong_session["sessionId"] = json!("s-9");
        assert_eq!(
            resolved(&home, &wrong_session)["reasons"],
            json!(["session_mismatch"])
        );
    }

    #[test]
    fn a_request_event_is_not_a_citable_reply() {
        let home = home();
        let (status, body) = call(
            &home,
            OWNER,
            "GET",
            "/api/v1/attribution/replies/ask-1",
            None,
        );
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["error"]["code"], "attribution_not_found");

        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["replyEventId"] = json!("ask-1");
        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified");
        assert!(body["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("not_a_reply")));
    }

    #[test]
    fn text_changed_after_it_was_recorded_is_not_verified() {
        let home = home();
        let reference = minted(&home, "reply-1")["reference"].clone();
        home.conn
            .execute(
                "UPDATE events SET payload_json = '{\"data\":\"ship today\"}' WHERE id = 'reply-1'",
                [],
            )
            .unwrap();

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified");
        assert_eq!(body["reasons"], json!(["stored_content_changed"]));
    }

    #[test]
    fn a_legacy_event_stays_readable_and_carries_no_verified_claim() {
        let home = home();
        home.conn
            .execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES ('old-1', 's-1', 'output', '{\"data\":\"old text\"}', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();

        let body = minted(&home, "old-1");
        assert_eq!(body["state"], "legacy");
        assert_eq!(body["reasons"], json!(["no_attribution_record"]));
        assert_eq!(body["reference"], Value::Null);
        assert_eq!(body.get("author"), None, "{body}");
        assert_eq!(body["reply"]["payload"]["data"], "old text");

        // A hand-built reference for it gains nothing.
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["replyEventId"] = json!("old-1");
        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "legacy");
        assert_eq!(body.get("author"), None, "{body}");
    }

    #[test]
    fn a_pruned_reply_is_unavailable_and_shows_no_text() {
        let home = home();
        let reference = minted(&home, "reply-1")["reference"].clone();
        home.conn
            .execute("DELETE FROM events WHERE id = 'reply-1'", [])
            .unwrap();

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unavailable");
        assert_eq!(body["reasons"], json!(["history_unavailable"]));
        assert_eq!(body.get("reply"), None, "{body}");

        // A wrong reference for pruned history is still just unverified.
        let mut wrong = reference.clone();
        wrong["contentDigest"] = json!("0".repeat(64));
        assert_eq!(resolved(&home, &wrong)["state"], "unverified");
    }

    #[test]
    fn malformed_and_caller_extended_references_are_rejected() {
        let home = home();
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["author"]["displayName"] = json!("Nova the Great");
        let (status, body) = call(
            &home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": reference })),
        );
        assert_eq!(status, 400, "{body}");
        assert_eq!(body["error"]["code"], "invalid_request");

        let (status, _) = call(&home, OWNER, "POST", "/api/v1/attribution/resolve", None);
        assert_eq!(status, 400);

        let mut other_profile = minted(&home, "reply-1")["reference"].clone();
        other_profile["profile"] = json!("coven.reply_attribution.v2");
        assert_eq!(
            resolved(&home, &other_profile)["reasons"],
            json!(["unsupported_profile"])
        );
    }

    #[test]
    fn the_routes_exist_only_under_a_supported_api_version() {
        let home = home();
        let (status, body) = call(
            &home,
            OWNER,
            "GET",
            "/api/v2/attribution/replies/reply-1",
            None,
        );
        assert_eq!(status, 404, "{body}");
        assert_eq!(body["error"]["code"], "invalid_request");
        assert_eq!(
            body["error"]["details"]["supportedApiVersions"],
            json!(["v1"])
        );
    }

    #[test]
    fn health_advertises_the_contract_to_the_owner_transport_only() {
        let home = home();
        let (_, owner) = call(&home, OWNER, "GET", "/api/v1/health", None);
        let (_, tcp) = call(&home, TCP, "GET", "/api/v1/health", None);
        assert_eq!(
            owner["capabilities"]["replyAttributionContracts"],
            json!([CONTRACT])
        );
        assert_eq!(tcp["capabilities"]["replyAttributionContracts"], json!([]));
    }
}
