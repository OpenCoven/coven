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
    /// A role the client says the speaker was playing. Never evidence: the
    /// daemon echoes it next to the author it recorded and nothing more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    represented_role: Option<String>,
}

const MAX_REPRESENTED_ROLE_CHARS: usize = 128;

fn validate_reference(reference: &Reference) -> std::result::Result<(), String> {
    match reference.represented_role.as_deref() {
        Some(role) if role.trim().is_empty() => {
            Err("representedRole must not be empty when present".to_string())
        }
        Some(role) if role.chars().count() > MAX_REPRESENTED_ROLE_CHARS => Err(format!(
            "representedRole exceeds {MAX_REPRESENTED_ROLE_CHARS} characters"
        )),
        _ => Ok(()),
    }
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
    kind: String,
    payload_json: String,
}

impl StoredEvent {
    /// An event the daemon would attribute if it wrote it today. Only such
    /// an event can be old text that predates attribution; any other kind
    /// plays no part in an exchange and is not citable at all.
    fn legacy(self) -> Option<Resolution> {
        matches!(
            EventRole::for_kind(&self.kind),
            Some(EventRole::Reply | EventRole::Summary)
        )
        .then(|| Resolution::legacy(self))
    }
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
    represented_role: Option<String>,
    /// Why this exchange cannot be continued by reference, if it cannot.
    continuation_refusal: Option<&'static str>,
}

impl Resolution {
    fn legacy(event: StoredEvent) -> Self {
        Self {
            state: State::Legacy,
            reasons: vec!["no_attribution_record"],
            session_id: event.session_id.clone(),
            evidence: None,
            event: Some(event),
            represented_role: None,
            continuation_refusal: Some("not_verified"),
        }
    }

    /// The reply has a record and the request it answers does not: half of
    /// the exchange predates attribution. Readable, never verified.
    fn request_unattributed(session_id: String, event: Option<StoredEvent>) -> Self {
        Self {
            state: State::Legacy,
            reasons: vec!["request_unattributed"],
            session_id,
            evidence: None,
            event,
            represented_role: None,
            continuation_refusal: Some("not_verified"),
        }
    }

    /// How a client must present this event. It describes what the daemon
    /// holds, whatever the reference claimed; only `state` says whether the
    /// claim was verified.
    fn label(&self) -> Option<&'static str> {
        let Some(evidence) = self.evidence.as_ref() else {
            return Some("unverified_historical_text");
        };
        match evidence.role {
            EventRole::Summary => Some("attributed_summary"),
            EventRole::Reply if evidence.conversation_id.is_none() => {
                Some("isolated_session_output")
            }
            EventRole::Reply if self.represented_role.is_some() => Some("represented_role"),
            EventRole::Reply => Some("direct_quotation"),
            EventRole::Request | EventRole::Receipt => None,
        }
    }
}

fn continuation_refusal(
    state: State,
    evidence: &Evidence,
    session: &SessionRecord,
) -> Option<&'static str> {
    if state != State::Verified {
        Some("not_verified")
    } else if evidence.role != EventRole::Reply {
        Some("not_a_reply")
    } else if evidence.conversation_id.is_none() {
        Some("isolated_session")
    } else if session.archived_at.is_some() {
        // Archived by the owner or by a Home reset: that exchange is closed,
        // even if its process has not been reaped yet.
        Some("session_archived")
    } else if session.execution_binding.is_some() {
        // A bound session takes input only through its adopted-input route.
        Some("adopted_session")
    } else {
        None
    }
}

struct Evidence {
    role: EventRole,
    conversation_id: Option<String>,
    author: AuthorBinding,
    request: RequestRef,
}

pub(crate) fn not_found() -> Result<ApiResponse> {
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
        "SELECT rowid, session_id, kind, payload_json FROM events WHERE id = ?1",
        params![event_id],
        |row| {
            Ok(StoredEvent {
                seq: row.get(0)?,
                session_id: row.get(1)?,
                kind: row.get(2)?,
                payload_json: row.get(3)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read event {event_id}"))
}

/// The request a reply answers, from the daemon's own records. `None` when
/// the reply answers an input that has no attribution record: an older
/// daemon wrote the question, so the parent cannot be evidenced.
fn daemon_request(conn: &Connection, attribution: &EventAttribution) -> Result<Option<RequestRef>> {
    let Some(event_id) = attribution.request_event_id.as_deref() else {
        return Ok(Some(RequestRef::Launch));
    };
    Ok(
        reply_attribution::get_event_attribution(conn, event_id)?.map(|request| {
            RequestRef::Input {
                event_id: event_id.to_string(),
                digest: request.content_digest,
            }
        }),
    )
}

/// `None` when the daemon holds no evidence for the request the event
/// answers; see [`daemon_request`].
fn evidence_for(
    conn: &Connection,
    attribution: &EventAttribution,
) -> Result<Option<(SessionRecord, Evidence)>> {
    let Some(request) = daemon_request(conn, attribution)? else {
        return Ok(None);
    };
    let session = store::get_session(conn, &attribution.session_id)?
        .context("attribution record outlived its session")?;
    let evidence = Evidence {
        role: attribution.role,
        conversation_id: session.conversation_id.clone(),
        author: author_binding(&session)?,
        request,
    };
    Ok(Some((session, evidence)))
}

/// Compare a reference with the daemon's evidence. `None` means nothing in
/// the store matches the reply event at all.
fn resolve_reference(conn: &Connection, reference: &Reference) -> Result<Option<Resolution>> {
    let attribution = reply_attribution::get_event_attribution(conn, &reference.reply_event_id)?;
    let event = load_event(conn, &reference.reply_event_id)?;
    let Some(attribution) = attribution else {
        // An older daemon wrote this event. It stays readable and nothing
        // about it is verified, whatever the reference claims.
        return Ok(event.and_then(StoredEvent::legacy));
    };
    let Some((session, evidence)) = evidence_for(conn, &attribution)? else {
        return Ok(Some(Resolution::request_unattributed(
            attribution.session_id,
            event,
        )));
    };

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
    if let RequestRef::Input { event_id, digest } = &evidence.request {
        // The question is half of the exchange: if its stored text no longer
        // matches what was recorded, the reply no longer answers it.
        if let Some(request) = load_event(conn, event_id)? {
            if &reply_attribution::content_digest(&request.payload_json) != digest {
                reasons.push("stored_request_changed");
            }
        }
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
        continuation_refusal: continuation_refusal(state, &evidence, &session),
        evidence: Some(evidence),
        event,
        represented_role: reference.represented_role.clone(),
    }))
}

/// Build the daemon's own reference for one event. `None` when the event is
/// unknown or plays no citable part in an exchange.
fn mint_reference(
    conn: &Connection,
    event_id: &str,
) -> Result<Option<(Option<Reference>, Resolution)>> {
    let Some(attribution) = reply_attribution::get_event_attribution(conn, event_id)? else {
        return Ok(load_event(conn, event_id)?
            .and_then(StoredEvent::legacy)
            .map(|resolution| (None, resolution)));
    };
    if !matches!(attribution.role, EventRole::Reply | EventRole::Summary) {
        return Ok(None);
    }
    let Some((_session, evidence)) = evidence_for(conn, &attribution)? else {
        let event = load_event(conn, event_id)?;
        return Ok(Some((
            None,
            Resolution::request_unattributed(attribution.session_id, event),
        )));
    };
    let reference = Reference {
        profile: CONTRACT.to_string(),
        conversation_id: evidence.conversation_id,
        session_id: attribution.session_id,
        reply_event_id: attribution.event_id,
        request: evidence.request,
        author: evidence.author,
        content_digest: attribution.content_digest,
        represented_role: None,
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
        "continuation": match resolution.continuation_refusal {
            Some(reason) => json!({ "eligible": false, "reason": reason }),
            None => json!({ "eligible": true }),
        },
    });
    if let Some(label) = resolution.label() {
        body["label"] = json!(label);
    }
    if let Some(role) = resolution.represented_role.as_deref() {
        body["representedRole"] = json!(role);
    }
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
    /// Present when the client wants to show the reply as an action that was
    /// carried out, not only as a statement.
    #[serde(default)]
    action: Option<ActionClaim>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ActionClaim {
    /// The daemon-written execution record that backs the claim.
    #[serde(default)]
    receipt_event_id: Option<String>,
}

/// Decide whether an action claim is backed by an execution receipt. The
/// only receipts are the daemon's own `exit` and `kill` records of the same
/// session: they name the executor (the session's author binding) and the
/// result the daemon observed. A message that says something was done is
/// never a receipt, whoever wrote it.
fn resolve_action(
    conn: &Connection,
    resolution: &Resolution,
    claim: &ActionClaim,
) -> Result<Value> {
    let unverified =
        |reason: &'static str| Ok(json!({ "state": "unverified", "reasons": [reason] }));
    let (State::Verified, Some(evidence)) = (resolution.state, resolution.evidence.as_ref()) else {
        return unverified("reply_not_verified");
    };
    let Some(receipt_id) = claim.receipt_event_id.as_deref() else {
        return unverified("receipt_required");
    };
    let record = reply_attribution::get_event_attribution(conn, receipt_id)?;
    let event = load_event(conn, receipt_id)?;
    let Some(record) = record else {
        return unverified(if event.is_some() {
            "receipt_unverifiable"
        } else {
            "receipt_not_found"
        });
    };
    if record.role != EventRole::Receipt {
        return unverified("not_an_execution_record");
    }
    if record.session_id != resolution.session_id {
        return unverified("receipt_session_mismatch");
    }
    let Some(event) = event else {
        return unverified("receipt_unavailable");
    };
    if reply_attribution::content_digest(&event.payload_json) != record.content_digest {
        return unverified("receipt_content_changed");
    }
    let Some(stored) = store::get_event_by_seq(conn, &event.session_id, event.seq)? else {
        return unverified("receipt_unavailable");
    };
    let observed = serde_json::from_str::<Value>(&stored.payload_json)
        .unwrap_or(Value::String(stored.payload_json));
    // A run that failed or was stopped substantiates no claim that something
    // was done. The client is still told who ran and what was observed.
    let succeeded = stored.kind == "exit" && observed["status"] == "completed";
    Ok(json!({
        "state": if succeeded { "verified" } else { "unverified" },
        "reasons": if succeeded { json!([]) } else { json!(["execution_not_successful"]) },
        "executor": evidence.author,
        "observedResult": observed,
        "receipt": {
            "eventId": stored.id,
            "kind": stored.kind,
            "digest": record.content_digest,
        },
    }))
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
    if let Err(message) = validate_reference(&request.reference) {
        return invalid_request(&message);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let Some(resolution) = resolve_reference(&conn, &request.reference)? else {
        return not_found();
    };
    let mut body = resolution_json(&conn, &resolution)?;
    if let Some(claim) = request.action.as_ref() {
        body["action"] = resolve_action(&conn, &resolution, claim)?;
    }
    json_response(200, &body)
}

/// The one answer for a continuation the daemon will not perform. Nothing
/// was delivered and nothing was started. Starting a new exchange is a
/// separate request the client must choose to make.
pub(crate) fn continuation_unavailable(
    reason: &'static str,
    state: Option<&'static str>,
) -> Result<ApiResponse> {
    let mut details = json!({
        "reason": reason,
        "startNew": { "requiresExplicitChoice": true },
    });
    if let Some(state) = state {
        details["state"] = json!(state);
    }
    api_error(
        409,
        "continuation_unavailable",
        "This exchange cannot be continued. Nothing was delivered and no new exchange was started.",
        Some(details),
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContinueRequest {
    reference: Reference,
    prompt: String,
}

/// Deliver a follow-up to the familiar and conversation a verified reference
/// names: as input while the session is live, or by a resume launch of the
/// Home conversation when it is not.
fn continue_reply(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    let request: ContinueRequest = match parse_body(body) {
        Ok(request) => request,
        Err(message) => return invalid_request(&message),
    };
    let prompt = request.prompt.trim();
    if prompt.is_empty() {
        return invalid_request("continue requires a non-empty string field `prompt`");
    }
    if let Err(message) = validate_reference(&request.reference) {
        return invalid_request(&message);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let Some(resolution) = resolve_reference(&conn, &request.reference)? else {
        return not_found();
    };
    if let Some(reason) = resolution.continuation_refusal {
        let state = (reason == "not_verified").then(|| resolution.state.as_str());
        return continuation_unavailable(reason, state);
    }
    let (Some(evidence), session) = (
        resolution.evidence.as_ref(),
        store::get_session(&conn, &resolution.session_id)?
            .context("a verified reference lost its session")?,
    ) else {
        return continuation_unavailable("not_verified", Some(resolution.state.as_str()));
    };
    let Some(conversation_id) = evidence.conversation_id.as_deref() else {
        return continuation_unavailable("isolated_session", None);
    };
    let scope = crate::main_session::find_scope_by_conversation(&conn, conversation_id)?;
    drop(conn);

    let response = match scope {
        Some(scope) => crate::main_session_routes::continue_bound_turn(
            coven_home,
            &scope,
            prompt,
            runtime,
            authority,
            &crate::main_session_routes::BoundContinuation {
                conversation_id,
                familiar_id: evidence.author.familiar_id.as_deref(),
                harness: &evidence.author.harness,
            },
        )?,
        None => {
            // No pointer holds this conversation. A reset rotates the pointer
            // and archives its session in one transaction, so reading the
            // session again after the lookup sees the archive whenever a
            // reset is the reason the lookup found nothing.
            let conn = store::open_store(&store_path(coven_home))?;
            let archived = store::get_session(&conn, &session.id)?
                .is_none_or(|current| current.archived_at.is_some());
            drop(conn);
            if archived {
                return continuation_unavailable("session_archived", None);
            }
            let input = json!({ "data": prompt }).to_string();
            let response =
                crate::api::record_input(coven_home, &session.id, Some(&input), runtime)?;
            if response.status == 409 && response.body.contains("session_not_live") {
                return continuation_unavailable("session_not_live", None);
            }
            response
        }
    };
    if !matches!(response.status, 201 | 202) {
        return Ok(response);
    }
    let delivered: Value =
        serde_json::from_str(&response.body).context("continuation returned a non-JSON body")?;
    let session_id = delivered["session"]["id"]
        .as_str()
        .unwrap_or(session.id.as_str())
        .to_string();
    let conn = store::open_store(&store_path(coven_home))?;
    let target =
        store::get_session(&conn, &session_id)?.context("the continued session disappeared")?;
    let mut body = json!({
        "ok": true,
        "contract": CONTRACT,
        "mode": delivered.get("mode").cloned().unwrap_or(json!("input")),
        "session": target,
        "conversationId": target.conversation_id,
        "author": author_binding(&target)?,
    });
    if let Some(conversation) = delivered.get("conversation") {
        body["conversation"] = conversation.clone();
    }
    json_response(response.status, &body)
}

/// Entry for every `/attribution/*` request, already behind the API version
/// gate. The access check comes first, before the body is parsed or the
/// store is opened.
pub(crate) fn route(
    coven_home: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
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
        ("POST", "/attribution/continue") => continue_reply(coven_home, body, runtime, authority),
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
        // A body another request screen would answer first still gets the
        // one refusal.
        let refused_screened = call(
            &home,
            TCP,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "contextAdmission": 1 })),
        );

        assert_eq!(refused_mint.0, 404);
        assert_eq!(refused_mint.1["error"]["code"], "attribution_not_found");
        for other in [
            &unknown_mint,
            &refused_resolve,
            &unknown_resolve,
            &refused_garbage,
            &refused_screened,
        ] {
            assert_eq!(other, &refused_mint);
        }
        let text = refused_mint.1.to_string();
        // Fixture identifiers only: the refusal must not echo any of them.
        for identifier in ["reply-1", "s-1", "conv-1", "nova"] {
            assert!(
                !text.contains(identifier),
                "refusal leaked identifier {identifier}: {text}"
            );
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

        // The unversioned legacy namespace never served these routes.
        for (method, path) in [
            ("GET", "/attribution/replies/reply-1"),
            ("POST", "/attribution/resolve"),
            ("POST", "/attribution/continue"),
        ] {
            let (status, body) = call(&home, OWNER, method, path, None);
            assert_eq!(status, 404, "{method} {path}: {body}");
            assert_eq!(body["error"]["code"], "not_found", "{method} {path}");
        }
    }

    #[test]
    fn a_reply_to_a_request_written_before_attribution_is_readable_and_not_verified() {
        let home = home();
        store::insert_session(&home.conn, &session("span", Some("conv-span"), "nova")).unwrap();
        // An older daemon wrote the question: an event with no attribution
        // record. This daemon wrote the answer.
        home.conn
            .execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES ('old-ask', 'span', 'input', '{\"data\":\"old question\"}', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        add(
            &home,
            "new-reply",
            "span",
            "output",
            r#"{"data":"new answer"}"#,
        );

        let body = minted(&home, "new-reply");
        assert_eq!(body["state"], "legacy", "{body}");
        assert_eq!(body["reasons"], json!(["request_unattributed"]));
        assert_eq!(body["reference"], Value::Null);
        assert_eq!(body["label"], "unverified_historical_text");
        assert_eq!(body["reply"]["payload"]["data"], "new answer");
        assert_eq!(
            body["continuation"],
            json!({ "eligible": false, "reason": "not_verified" })
        );

        // A hand-built reference that calls the reply an answer to the launch
        // gains nothing.
        let mut built = minted(&home, "reply-1")["reference"].clone();
        built["conversationId"] = json!("conv-span");
        built["sessionId"] = json!("span");
        built["replyEventId"] = json!("new-reply");
        built["request"] = json!({ "kind": "launch" });
        let body = resolved(&home, &built);
        assert_eq!(body["state"], "legacy", "{body}");
        assert_eq!(body["reasons"], json!(["request_unattributed"]));
    }

    #[test]
    fn an_event_that_is_no_part_of_an_exchange_is_not_citable() {
        let home = home();
        // Written by this daemon, with no role in an exchange. It is not old
        // text, so it must not be offered as unverified historical text.
        add(&home, "err-1", "s-1", "error", r#"{"message":"boom"}"#);
        let unknown = call(
            &home,
            OWNER,
            "GET",
            "/api/v1/attribution/replies/nope",
            None,
        );

        let mint = call(
            &home,
            OWNER,
            "GET",
            "/api/v1/attribution/replies/err-1",
            None,
        );
        assert_eq!(mint, unknown);
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["replyEventId"] = json!("err-1");
        let resolve = call(
            &home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": reference })),
        );
        assert_eq!(resolve, unknown);
    }

    #[test]
    fn a_request_rewritten_after_it_was_recorded_is_not_verified() {
        let home = home();
        let reference = minted(&home, "reply-2")["reference"].clone();
        home.conn
            .execute(
                "UPDATE events SET payload_json = '{\"data\":\"a different question\"}'
                 WHERE id = 'ask-2'",
                [],
            )
            .unwrap();

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified", "{body}");
        assert_eq!(body["reasons"], json!(["stored_request_changed"]));
        assert_eq!(minted(&home, "reply-2")["state"], "unverified");
    }

    // --- labels ------------------------------------------------------------

    #[test]
    fn a_reply_in_a_durable_conversation_is_a_direct_quotation_that_can_continue() {
        let home = home();
        let body = minted(&home, "reply-1");
        assert_eq!(body["label"], "direct_quotation");
        assert_eq!(body["continuation"], json!({ "eligible": true }));
        let body = resolved(&home, &body["reference"]);
        assert_eq!(body["label"], "direct_quotation");
    }

    #[test]
    fn a_summary_is_labelled_as_a_summary_never_as_the_reply() {
        let home = home();
        add(
            &home,
            "sum-1",
            "s-1",
            "cast.summary",
            r#"{"text":"they agreed to ship"}"#,
        );

        let body = minted(&home, "sum-1");
        assert_eq!(body["state"], "verified");
        assert_eq!(body["label"], "attributed_summary");
        assert_eq!(
            body["continuation"],
            json!({ "eligible": false, "reason": "not_a_reply" })
        );
        assert_eq!(
            resolved(&home, &body["reference"])["label"],
            "attributed_summary"
        );
    }

    #[test]
    fn a_represented_role_names_the_actual_speaker() {
        let home = home();
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        reference["representedRole"] = json!("The Captain");

        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "verified");
        assert_eq!(body["label"], "represented_role");
        assert_eq!(body["representedRole"], "The Captain");
        assert_eq!(body["author"]["familiarId"], "nova");

        // A role is not an author: naming the role as the speaker fails.
        reference["author"]["familiarId"] = json!("the-captain");
        let body = resolved(&home, &reference);
        assert_eq!(body["state"], "unverified");
        assert_eq!(body["reasons"], json!(["author_mismatch"]));
        assert_eq!(body["author"]["familiarId"], "nova");

        let mut too_long = minted(&home, "reply-1")["reference"].clone();
        too_long["representedRole"] = json!("r".repeat(129));
        let (status, _) = call(
            &home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": too_long })),
        );
        assert_eq!(status, 400);
    }

    #[test]
    fn isolated_output_presented_as_a_continuing_conversation_is_not_verified() {
        let home = home();
        store::insert_session(&home.conn, &session("lone", None, "nova")).unwrap();
        add(
            &home,
            "lone-reply",
            "lone",
            "output",
            r#"{"data":"one-off"}"#,
        );

        // Presented honestly it is verified, and labelled for what it is.
        let honest = minted(&home, "lone-reply");
        assert_eq!(honest["state"], "verified");
        assert_eq!(honest["label"], "isolated_session_output");
        assert_eq!(
            honest["continuation"],
            json!({ "eligible": false, "reason": "isolated_session" })
        );

        // Presented as part of the Home conversation it is not.
        let mut dressed_up = honest["reference"].clone();
        dressed_up["conversationId"] = json!("conv-1");
        let body = resolved(&home, &dressed_up);
        assert_eq!(body["state"], "unverified");
        assert_eq!(body["reasons"], json!(["conversation_mismatch"]));
        assert_eq!(body["label"], "isolated_session_output");
        assert_eq!(
            body["continuation"],
            json!({ "eligible": false, "reason": "not_verified" })
        );
    }

    #[test]
    fn legacy_text_is_labelled_unverified_historical_text() {
        let home = home();
        home.conn
            .execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES
                    ('old-1', 's-1', 'output', '{\"data\":\"old\"}', '2026-01-01T00:00:00Z'),
                    ('old-summary', 's-1', 'cast.summary', '{\"text\":\"old summary\"}', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let body = minted(&home, "old-1");
        assert_eq!(body["label"], "unverified_historical_text");
        assert_eq!(
            body["continuation"],
            json!({ "eligible": false, "reason": "not_verified" })
        );
        assert_eq!(minted(&home, "old-summary")["state"], "legacy");
    }

    #[test]
    fn legacy_requests_and_receipts_are_not_citable() {
        let home = home();
        home.conn
            .execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES
                    ('old-input', 's-1', 'input', '{\"data\":\"old question\"}', '2026-01-01T00:00:00Z'),
                    ('old-exit', 's-1', 'exit', '{\"status\":\"completed\"}', '2026-01-01T00:00:00Z'),
                    ('old-kill', 's-1', 'kill', '{\"status\":\"killed\"}', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let unknown_mint = call(
            &home,
            OWNER,
            "GET",
            "/api/v1/attribution/replies/not-found",
            None,
        );
        let mut reference = minted(&home, "reply-1")["reference"].clone();
        let mut unknown_reference = reference.clone();
        unknown_reference["replyEventId"] = json!("not-found");
        let unknown_resolve = call(
            &home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": unknown_reference })),
        );

        for event_id in ["old-input", "old-exit", "old-kill"] {
            let mint = call(
                &home,
                OWNER,
                "GET",
                &format!("/api/v1/attribution/replies/{event_id}"),
                None,
            );
            assert_eq!(mint, unknown_mint, "{event_id}");

            reference["replyEventId"] = json!(event_id);
            let resolve = call(
                &home,
                OWNER,
                "POST",
                "/api/v1/attribution/resolve",
                Some(&json!({ "reference": reference })),
            );
            assert_eq!(resolve, unknown_resolve, "{event_id}");
        }
    }

    // --- actions -----------------------------------------------------------

    fn resolved_action(home: &Home, reference: &Value, action: Value) -> Value {
        let (status, body) = call(
            home,
            OWNER,
            "POST",
            "/api/v1/attribution/resolve",
            Some(&json!({ "reference": reference, "action": action })),
        );
        assert_eq!(status, 200, "{body}");
        body
    }

    #[test]
    fn an_action_is_verified_only_with_the_daemons_own_execution_record() {
        let home = home();
        add(
            &home,
            "exit-1",
            "s-1",
            "exit",
            r#"{"status":"completed","exitCode":0}"#,
        );
        let reference = minted(&home, "reply-2")["reference"].clone();

        let body = resolved_action(&home, &reference, json!({ "receiptEventId": "exit-1" }));
        assert_eq!(body["state"], "verified");
        let action = &body["action"];
        assert_eq!(action["state"], "verified", "{body}");
        assert_eq!(action["reasons"], json!([]));
        assert_eq!(action["executor"], body["author"]);
        assert_eq!(action["executor"]["familiarId"], "nova");
        assert_eq!(
            action["observedResult"],
            json!({ "status": "completed", "exitCode": 0 })
        );
        assert_eq!(action["receipt"]["eventId"], "exit-1");
        assert_eq!(action["receipt"]["kind"], "exit");
        assert_eq!(action["receipt"]["digest"].as_str().map(str::len), Some(64));

        // Without an action claim the answer says nothing about actions.
        assert_eq!(resolved(&home, &reference).get("action"), None);
    }

    #[test]
    fn an_action_claim_supported_only_by_a_message_is_not_verified() {
        let home = home();
        add(
            &home,
            "done",
            "s-1",
            "output",
            r#"{"data":"I deployed it. Receipt: ok"}"#,
        );
        let reference = minted(&home, "done")["reference"].clone();

        // The message itself is attributed; the action it claims is not.
        let no_receipt = resolved_action(&home, &reference, json!({}));
        assert_eq!(no_receipt["state"], "verified");
        assert_eq!(no_receipt["action"]["state"], "unverified");
        assert_eq!(no_receipt["action"]["reasons"], json!(["receipt_required"]));
        assert_eq!(no_receipt["action"].get("executor"), None);
        assert_eq!(no_receipt["action"].get("observedResult"), None);

        // Pointing at the message as its own receipt does not help.
        let message = resolved_action(&home, &reference, json!({ "receiptEventId": "done" }));
        assert_eq!(message["action"]["state"], "unverified");
        assert_eq!(
            message["action"]["reasons"],
            json!(["not_an_execution_record"])
        );
    }

    #[test]
    fn a_receipt_that_does_not_match_the_reply_is_not_verified() {
        let home = home();
        add(
            &home,
            "exit-1",
            "s-1",
            "exit",
            r#"{"status":"completed","exitCode":0}"#,
        );
        store::insert_session(&home.conn, &session("s-2", Some("conv-2"), "echo")).unwrap();
        add(
            &home,
            "other-exit",
            "s-2",
            "exit",
            r#"{"status":"completed","exitCode":0}"#,
        );
        home.conn
            .execute(
                "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES ('old-exit', 's-1', 'exit', '{\"status\":\"completed\"}', '2026-01-01T00:00:00Z')",
                [],
            )
            .unwrap();
        let reference = minted(&home, "reply-2")["reference"].clone();
        let reasons = |receipt: &str, reference: &Value| {
            resolved_action(&home, reference, json!({ "receiptEventId": receipt }))["action"]
                ["reasons"]
                .clone()
        };

        assert_eq!(
            reasons("other-exit", &reference),
            json!(["receipt_session_mismatch"])
        );
        assert_eq!(
            reasons("no-such-event", &reference),
            json!(["receipt_not_found"])
        );
        assert_eq!(
            reasons("old-exit", &reference),
            json!(["receipt_unverifiable"])
        );

        // A good receipt cannot rescue a reply that is not verified.
        let mut forged = reference.clone();
        forged["contentDigest"] = json!("0".repeat(64));
        assert_eq!(reasons("exit-1", &forged), json!(["reply_not_verified"]));

        // A receipt rewritten after the fact is not a receipt.
        home.conn
            .execute(
                "UPDATE events SET payload_json = '{\"status\":\"completed\",\"exitCode\":0,\"note\":\"x\"}'
                 WHERE id = 'exit-1'",
                [],
            )
            .unwrap();
        assert_eq!(
            reasons("exit-1", &reference),
            json!(["receipt_content_changed"])
        );
    }

    #[test]
    fn an_execution_that_failed_or_was_killed_verifies_no_action() {
        let home = home();
        add(
            &home,
            "exit-bad",
            "s-1",
            "exit",
            r#"{"status":"failed","exitCode":1}"#,
        );
        add(&home, "kill-1", "s-1", "kill", r#"{"status":"killed"}"#);
        let reference = minted(&home, "reply-2")["reference"].clone();

        for (receipt, kind) in [("exit-bad", "exit"), ("kill-1", "kill")] {
            let body = resolved_action(&home, &reference, json!({ "receiptEventId": receipt }));
            let action = &body["action"];
            assert_eq!(body["state"], "verified", "{receipt}: {body}");
            assert_eq!(action["state"], "unverified", "{receipt}: {body}");
            assert_eq!(action["reasons"], json!(["execution_not_successful"]));
            // The client is still told what the daemon observed and who ran.
            assert_eq!(action["receipt"]["kind"], kind);
            assert_eq!(action["executor"], body["author"]);
            assert!(action["observedResult"]["status"].is_string(), "{body}");
        }
    }

    #[test]
    fn the_exit_the_event_writer_records_is_a_usable_receipt() {
        let home = home();
        let writer =
            crate::event_writer::EventWriter::start(home.dir.path().to_path_buf()).unwrap();
        writer
            .record_exit(
                "s-1",
                crate::pty_runner::PtyRunResult {
                    status: "completed",
                    exit_code: Some(0),
                },
            )
            .unwrap();
        let exit_id: String = home
            .conn
            .query_row(
                "SELECT id FROM events WHERE session_id = 's-1' AND kind = 'exit'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let reference = minted(&home, "reply-2")["reference"].clone();

        let body = resolved_action(&home, &reference, json!({ "receiptEventId": exit_id }));
        assert_eq!(body["action"]["state"], "verified", "{body}");
        assert_eq!(body["action"]["observedResult"]["exitCode"], 0);
    }

    // --- continue by reference -------------------------------------------

    use crate::api::SessionLaunch;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    /// Stands in for the daemon's process table. A fresh one is a daemon that
    /// just restarted: no session is live.
    #[derive(Default)]
    struct Runtime {
        launches: RefCell<Vec<SessionLaunch>>,
        inputs: RefCell<Vec<(String, String)>>,
        startup_outcomes: RefCell<VecDeque<crate::main_session_start::StartupOutcome>>,
    }

    impl SessionRuntime for Runtime {
        fn launch_session(&self, launch: &SessionLaunch) -> Result<()> {
            self.launches.borrow_mut().push(launch.clone());
            Ok(())
        }

        fn launch_main_session(
            &self,
            launch: &SessionLaunch,
            _writer: Option<crate::maintenance_gate::WriterLease>,
        ) -> Result<crate::main_session_start::StartupOutcome> {
            self.launch_session(launch)?;
            Ok(self
                .startup_outcomes
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| {
                    crate::main_session_start::StartupOutcome::Ready(
                        launch.conversation_id.clone().unwrap(),
                    )
                }))
        }

        fn live_session_accepts_turn(&self, session_id: &str) -> Result<Option<bool>> {
            Ok(self
                .launches
                .borrow()
                .iter()
                .any(|launch| launch.id == session_id)
                .then_some(true))
        }

        fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
            let data = payload["data"].as_str().unwrap_or_default().to_string();
            self.inputs
                .borrow_mut()
                .push((session_id.to_string(), data));
            Ok(())
        }

        fn kill_session(&self, _session_id: &str) -> Result<()> {
            Ok(())
        }
    }

    struct Daemon {
        home: Home,
        root: String,
    }

    fn call_with(
        daemon: &Daemon,
        runtime: &Runtime,
        authority: RequestAuthority,
        method: &str,
        path: &str,
        body: Value,
    ) -> (u16, Value) {
        let response = crate::api::handle_request_with_runtime_and_authority(
            method,
            path,
            daemon.home.dir.path(),
            None,
            Some(&body.to_string()),
            runtime,
            authority,
        )
        .unwrap();
        (
            response.status,
            serde_json::from_str(&response.body).unwrap(),
        )
    }

    /// A Home conversation with one exchange, and the reference to its reply.
    fn home_conversation(runtime: &Runtime) -> (Daemon, Value, Value) {
        let dir = tempfile::tempdir().unwrap();
        let root_dir = dir.path().join("project");
        std::fs::create_dir_all(&root_dir).unwrap();
        let root = root_dir
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        std::fs::write(
            dir.path().join("familiars.toml"),
            "[[familiar]]\nid = \"nova\"\ndisplay_name = \"Nova\"\nrole = \"Lead\"\ndescription = \"Fronts Home.\"\n",
        )
        .unwrap();
        let conn = store::open_store(&store_path(dir.path())).unwrap();
        let daemon = Daemon {
            home: Home { dir, conn },
            root,
        };
        let (status, first) = call_with(
            &daemon,
            runtime,
            OWNER,
            "POST",
            "/api/v1/main-session/turn",
            json!({ "prompt": "what is the plan?", "projectRoot": daemon.root }),
        );
        assert_eq!(status, 201, "{first}");
        let session_id = first["session"]["id"].as_str().unwrap().to_string();
        add(
            &daemon.home,
            "home-reply",
            &session_id,
            "output",
            r#"{"data":"ship on Friday"}"#,
        );
        let reference = minted(&daemon.home, "home-reply")["reference"].clone();
        (daemon, first, reference)
    }

    fn continue_with(
        daemon: &Daemon,
        runtime: &Runtime,
        authority: RequestAuthority,
        reference: &Value,
    ) -> (u16, Value) {
        call_with(
            daemon,
            runtime,
            authority,
            "POST",
            "/api/v1/attribution/continue",
            json!({ "reference": reference, "prompt": "and after that?" }),
        )
    }

    fn pointer(daemon: &Daemon) -> crate::main_session::MainSessionRecord {
        crate::main_session::get_main_session(
            &daemon.home.conn,
            crate::main_session::INSTANCE_MAIN_SCOPE_KEY,
        )
        .unwrap()
        .unwrap()
    }

    fn assert_unavailable(response: &(u16, Value), reason: &str) {
        let (status, body) = response;
        assert_eq!(*status, 409, "{body}");
        assert_eq!(body["error"]["code"], "continuation_unavailable", "{body}");
        assert_eq!(body["error"]["details"]["reason"], reason, "{body}");
        assert_eq!(
            body["error"]["details"]["startNew"]["requiresExplicitChoice"], true,
            "{body}"
        );
    }

    #[test]
    fn continuing_a_live_conversation_pipes_the_prompt_to_the_same_session() {
        let runtime = Runtime::default();
        let (daemon, first, reference) = home_conversation(&runtime);

        let (status, body) = continue_with(&daemon, &runtime, OWNER, &reference);
        assert_eq!(status, 202, "{body}");
        assert_eq!(body["mode"], "input");
        assert_eq!(body["session"]["id"], first["session"]["id"]);
        assert_eq!(body["conversationId"], reference["conversationId"]);
        assert_eq!(body["author"], reference["author"]);
        let inputs = runtime.inputs.borrow();
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].0, first["session"]["id"].as_str().unwrap());
        assert!(inputs[0].1.ends_with("and after that?"), "{inputs:?}");
    }

    #[test]
    fn after_a_restart_the_same_conversation_resumes_with_the_same_familiar() {
        let before = Runtime::default();
        let (daemon, first, reference) = home_conversation(&before);
        let after_restart = Runtime::default();

        let (status, body) = continue_with(&daemon, &after_restart, OWNER, &reference);
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["mode"], "launched");
        assert_eq!(body["conversation"], "resume");
        assert_ne!(body["session"]["id"], first["session"]["id"]);
        assert_eq!(
            body["session"]["conversation_id"],
            reference["conversationId"]
        );
        assert_eq!(body["session"]["familiar_id"], "nova");
        assert_eq!(body["conversationId"], reference["conversationId"]);
        assert_eq!(body["author"], reference["author"]);
        assert_eq!(after_restart.launches.borrow().len(), 1);

        // The cited exchange is still there, and still verified.
        let cited = resolved(&daemon.home, &reference);
        assert_eq!(cited["state"], "verified");
        assert_eq!(cited["reply"]["payload"]["data"], "ship on Friday");
    }

    #[test]
    fn continuing_a_read_only_scope_by_reference_stays_read_only() {
        let before = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&before);
        daemon
            .home
            .conn
            .execute("UPDATE main_sessions SET permission = 'read-only'", [])
            .unwrap();
        let after_restart = Runtime::default();

        let (status, body) = continue_with(&daemon, &after_restart, OWNER, &reference);
        assert_eq!(status, 201, "{body}");
        assert_eq!(body["conversation"], "resume");
        assert_eq!(
            after_restart.launches.borrow()[0].launch_policy,
            Some(crate::harness::LaunchPolicy::ReadOnlyScope)
        );
    }

    #[test]
    fn a_stale_resume_is_reported_and_starts_no_new_exchange() {
        let before = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&before);
        let conversation = pointer(&daemon).conversation_id;
        let after_restart = Runtime::default();
        after_restart
            .startup_outcomes
            .borrow_mut()
            .push_back(crate::main_session_start::StartupOutcome::Stale);

        let response = continue_with(&daemon, &after_restart, OWNER, &reference);
        assert_unavailable(&response, "conversation_not_resumable");
        // One resume attempt, no silent retry as a fresh conversation, and
        // the pointer still names the conversation that was cited.
        assert_eq!(after_restart.launches.borrow().len(), 1);
        assert_eq!(pointer(&daemon).conversation_id, conversation);

        // Starting over is a separate request the client has to choose.
        let (status, fresh) = call_with(
            &daemon,
            &after_restart,
            OWNER,
            "POST",
            "/api/v1/main-session/reset",
            json!({}),
        );
        assert_eq!(status, 200, "{fresh}");
        assert_ne!(pointer(&daemon).conversation_id, conversation);
    }

    #[test]
    fn a_conversation_that_was_reset_cannot_be_continued_by_an_old_reference() {
        let runtime = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&runtime);
        let (status, _) = call_with(
            &daemon,
            &runtime,
            OWNER,
            "POST",
            "/api/v1/main-session/reset",
            json!({}),
        );
        assert_eq!(status, 200);
        let launches = runtime.launches.borrow().len();

        let response = continue_with(&daemon, &runtime, OWNER, &reference);
        assert_unavailable(&response, "session_archived");
        assert_eq!(runtime.launches.borrow().len(), launches);
        assert!(runtime.inputs.borrow().is_empty());
    }

    #[test]
    fn a_reference_that_is_not_verified_delivers_nothing() {
        let runtime = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&runtime);
        let mut forged = reference.clone();
        forged["contentDigest"] = json!("0".repeat(64));

        let response = continue_with(&daemon, &runtime, OWNER, &forged);
        assert_unavailable(&response, "not_verified");
        assert_eq!(response.1["error"]["details"]["state"], "unverified");
        assert!(runtime.inputs.borrow().is_empty());
        assert_eq!(
            runtime.launches.borrow().len(),
            1,
            "only the first turn launched"
        );
    }

    #[test]
    fn a_refused_caller_cannot_continue_and_learns_nothing() {
        let runtime = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&runtime);
        let mut unknown = reference.clone();
        unknown["replyEventId"] = json!("no-such-event");

        let refused = continue_with(&daemon, &runtime, TCP, &reference);
        let not_found = continue_with(&daemon, &runtime, OWNER, &unknown);
        assert_eq!(refused.0, 404);
        assert_eq!(refused.1["error"]["code"], "attribution_not_found");
        assert_eq!(refused, not_found);
        assert!(runtime.inputs.borrow().is_empty());
    }

    #[test]
    fn a_session_outside_home_continues_only_while_it_is_live() {
        let runtime = Runtime::default();
        let home = home();
        let daemon = Daemon {
            home,
            root: String::new(),
        };
        let reference = minted(&daemon.home, "reply-2")["reference"].clone();

        let (status, body) = continue_with(&daemon, &runtime, OWNER, &reference);
        assert_eq!(status, 202, "{body}");
        assert_eq!(body["session"]["id"], "s-1");
        assert_eq!(runtime.inputs.borrow().len(), 1);

        // After a restart nothing owns that process and nothing can resume it.
        store::update_session_status(
            &daemon.home.conn,
            "s-1",
            "failed",
            None,
            "2026-12-09T00:10:00Z",
        )
        .unwrap();
        let response = continue_with(&daemon, &Runtime::default(), OWNER, &reference);
        assert_unavailable(&response, "session_not_live");
    }

    #[test]
    fn isolated_output_cannot_be_continued_as_a_conversation() {
        let runtime = Runtime::default();
        let home = home();
        store::insert_session(&home.conn, &session("lone", None, "nova")).unwrap();
        add(
            &home,
            "lone-reply",
            "lone",
            "output",
            r#"{"data":"one-off"}"#,
        );
        let daemon = Daemon {
            home,
            root: String::new(),
        };
        let reference = minted(&daemon.home, "lone-reply")["reference"].clone();
        assert_eq!(reference["conversationId"], Value::Null);

        let response = continue_with(&daemon, &runtime, OWNER, &reference);
        assert_unavailable(&response, "isolated_session");
        assert!(runtime.inputs.borrow().is_empty());
    }

    #[test]
    fn continue_requires_a_prompt() {
        let runtime = Runtime::default();
        let (daemon, _first, reference) = home_conversation(&runtime);
        let (status, body) = call_with(
            &daemon,
            &runtime,
            OWNER,
            "POST",
            "/api/v1/attribution/continue",
            json!({ "reference": reference, "prompt": "  " }),
        );
        assert_eq!(status, 400, "{body}");
        assert!(runtime.inputs.borrow().is_empty());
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
