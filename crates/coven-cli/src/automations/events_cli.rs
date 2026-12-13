//! Owner-local view of committed Automations events, through the daemon's
//! `events.read.v1` control action. Never opens the store or starts a daemon,
//! and never prints daemon error text.
use anyhow::{anyhow, bail, Result};
use coven_client::{DaemonClient, DaemonEndpoint};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::contract::types::{CommandStreamRef, EventKind, StreamKind, Timestamp};
use super::lease_cli::valid_id;

const ACTION: &str = "coven.automations.events.read.v1";
const SCHEMA: &str = "coven.automations.events.v1";
const ARGUMENTS_INVALID: &str = "automation event read arguments are invalid";
const RESPONSE_INVALID: &str = "automation event read response is invalid";
/// The largest cursor the contract carries: JSON's largest safe integer.
pub(crate) const CURSOR_MAX: u64 = 9_007_199_254_740_991;

/// Which event stream to read. The feed is every stream's events in the order
/// the daemon committed them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum StreamArg {
    Feed,
    Automation,
    Occurrence,
    Run,
}

impl StreamArg {
    fn kind(self) -> StreamKind {
        match self {
            Self::Feed => StreamKind::Feed,
            Self::Automation => StreamKind::Automation,
            Self::Occurrence => StreamKind::Occurrence,
            Self::Run => StreamKind::Run,
        }
    }
}

/// One page request, as the operator typed it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Query<'a> {
    pub(crate) stream: StreamArg,
    pub(crate) id: Option<&'a str>,
    pub(crate) after: Option<u64>,
    pub(crate) from: Option<&'a str>,
    pub(crate) limit: u16,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct Stream {
    kind: StreamKind,
    id: String,
}

/// One event's public fields: what it is, where it sits and what it is about.
/// Its payload, summary, producer and causation stay in the daemon.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Event {
    event_id: String,
    stream: Stream,
    sequence: u64,
    recorded_at: String,
    kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    automation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurrence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt_id: Option<String>,
}

/// The daemon's page, read for the fields this command checks and shows.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WirePage {
    stream: Stream,
    #[serde(default)]
    after: Option<u64>,
    events: Vec<Event>,
    #[serde(default)]
    next_after: Option<u64>,
}

/// The checked page this command prints.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    schema_version: &'static str,
    stream: Stream,
    after: Option<u64>,
    events: Vec<Event>,
    next_after: Option<u64>,
    /// The page holds as many events as the limit allows, so more may follow.
    page_full: bool,
}

pub(crate) fn run(query: &Query<'_>, as_json: bool) -> Result<()> {
    let request = request(query)?;
    let home = crate::paths::coven_home_dir()
        .map_err(|_| anyhow!("cannot resolve Coven home for automation event read"))?;
    let endpoint = DaemonEndpoint::discover(home).map_err(|_| {
        anyhow!("owner-local Coven daemon unavailable; check `coven daemon status`")
    })?;
    if !endpoint.is_owner_local() {
        bail!("automation event reads require owner-local daemon IPC");
    }
    let response = DaemonClient::new(endpoint)
        .request_json("POST", "/api/v1/actions", Some(&request))
        .map_err(|_| anyhow!("automation event read could not reach a compatible owner-local daemon; check `coven daemon status`"))?;
    // Never propagate daemon error text: it can include database paths or logs.
    if response.status != 200 {
        if let Some(message) = known_refusal(response.status, &response.body) {
            bail!(message);
        }
        bail!(
            "automation event read was refused by the daemon (HTTP {})",
            response.status
        );
    }
    let response: Value =
        serde_json::from_slice(&response.body).map_err(|_| anyhow!(RESPONSE_INVALID))?;
    let page = project(&response, query)?;
    print!("{}", render(&page, as_json)?);
    Ok(())
}

/// The stream a query names. The feed has one id, which the operator does not
/// type; every other kind needs the id of the thing whose events it holds.
fn stream(kind: StreamArg, id: Option<&str>) -> Option<Stream> {
    let id = match (kind, id) {
        (StreamArg::Feed, None) => "all",
        (StreamArg::Feed, Some(_)) | (_, None) => return None,
        (_, Some(id)) => id,
    };
    let stream = Stream {
        kind: kind.kind(),
        id: id.to_owned(),
    };
    // The daemon's own parser decides what a stream id may be.
    let accepted = valid_id(id)
        && serde_json::to_value(&stream)
            .is_ok_and(|stream| serde_json::from_value::<CommandStreamRef>(stream).is_ok());
    accepted.then_some(stream)
}

pub(crate) fn valid_stream(kind: StreamArg, id: Option<&str>) -> bool {
    stream(kind, id).is_some()
}

fn is_time(value: &str) -> bool {
    value.len() <= 64
        && serde_json::from_value::<Timestamp>(json!(value)).is_ok()
        && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn request(query: &Query<'_>) -> Result<Value> {
    let stream = stream(query.stream, query.id).ok_or_else(|| anyhow!(ARGUMENTS_INVALID))?;
    if !(1..=1000).contains(&query.limit)
        || (query.after.is_some() && query.from.is_some())
        || query.after.is_some_and(|after| after > CURSOR_MAX)
        || query.from.is_some_and(|from| !is_time(from))
    {
        bail!(ARGUMENTS_INVALID);
    }
    let mut request = json!({"action": ACTION, "stream": stream, "limit": query.limit});
    if let Some(after) = query.after {
        request["after"] = json!(after);
    }
    if let Some(from) = query.from {
        request["from"] = json!(from);
    }
    Ok(request)
}

/// A typed refusal an operator can act on, recognized by status, code and
/// action together. Its message is never shown.
fn known_refusal(status: u16, body: &[u8]) -> Option<&'static str> {
    let body: Value = serde_json::from_slice(body).ok()?;
    if body["action"] != ACTION {
        return None;
    }
    match (status, body["error"]["code"].as_str()?) {
        (404, "NOT_FOUND") => Some("automation event stream not found"),
        (410, "CURSOR_EXPIRED") => Some(
            "the cursor is older than the events the daemon still holds; start again with \
             `--from <time>` or without `--after`",
        ),
        (403, "AUTHORITY_REQUIRED") => {
            Some("automation event reads require owner-local daemon IPC")
        }
        (400, "VALIDATION_FAILED") => Some("the daemon refused the event read as invalid"),
        _ => None,
    }
}

/// Checks the daemon's page against the request before any of it is shown: it
/// is this stream's page, it starts where the request asked, and its cursor
/// follows its events.
fn project(response: &Value, query: &Query<'_>) -> Result<Page> {
    let invalid = || anyhow!(RESPONSE_INVALID);
    if response["ok"] != true
        || response["accepted"] != true
        || response["status"] != "completed"
        || response["action"] != ACTION
        || !response["event"].is_null()
    {
        return Err(invalid());
    }
    let page: WirePage =
        serde_json::from_value(response["result"].clone()).map_err(|_| invalid())?;
    let limit = usize::from(query.limit);
    if Some(&page.stream) != stream(query.stream, query.id).as_ref()
        || query.after.is_some_and(|after| page.after != Some(after))
        || page.after.is_some_and(|after| after > CURSOR_MAX)
        || page.next_after.is_some_and(|next| next > CURSOR_MAX)
        || page.events.len() > limit
    {
        return Err(invalid());
    }
    // A cursor counts from zero, so the start of a stream sits one before it.
    let start = page.after.map_or(-1, i128::from);
    let next = page.next_after.map_or(-1, i128::from);
    let one_stream = query.stream != StreamArg::Feed;
    let mut previous = start;
    for event in &page.events {
        let ids = [
            Some(&event.event_id),
            Some(&event.stream.id),
            event.automation_id.as_ref(),
            event.occurrence_id.as_ref(),
            event.run_id.as_ref(),
            event.attempt_id.as_ref(),
        ];
        if ids.into_iter().flatten().any(|id| !valid_id(id))
            || !is_time(&event.recorded_at)
            || event.sequence > CURSOR_MAX
        {
            return Err(invalid());
        }
        if one_stream {
            // One stream's cursor is its events' own sequence.
            let sequence = i128::from(event.sequence);
            if event.stream != page.stream || sequence <= previous {
                return Err(invalid());
            }
            previous = sequence;
        } else {
            // The feed's cursor is a feed position, which no event carries.
            previous += 1;
        }
    }
    let follows = match (page.events.is_empty(), one_stream) {
        (true, _) => next == start,
        (false, true) => next == previous,
        (false, false) => next >= previous,
    };
    if !follows {
        return Err(invalid());
    }
    Ok(Page {
        schema_version: SCHEMA,
        page_full: page.events.len() == limit,
        stream: page.stream,
        after: page.after,
        events: page.events,
        next_after: page.next_after,
    })
}

/// A stream kind or event kind as the contract spells it.
fn name(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value)? {
        Value::String(name) => Ok(name),
        _ => Err(anyhow!(RESPONSE_INVALID)),
    }
}

/// Serializes only the checked page; never daemon reasons or arbitrary fields.
fn render(page: &Page, as_json: bool) -> Result<String> {
    if as_json {
        return Ok(format!("{}\n", serde_json::to_string_pretty(page)?));
    }
    let mut output = format!(
        "Automations events (owner-local): {} {}\n",
        name(&page.stream.kind)?,
        page.stream.id
    );
    match (page.events.is_empty(), page.after) {
        (false, _) => output.push_str("SEQUENCE  RECORDED  STREAM  EVENT\n"),
        (true, Some(after)) => output.push_str(&format!("No events after cursor {after}.\n")),
        (true, None) => output.push_str("No events.\n"),
    }
    for event in &page.events {
        output.push_str(&format!(
            "{}  {}  {}:{}  {}\n",
            event.sequence,
            event.recorded_at,
            name(&event.stream.kind)?,
            event.stream.id,
            name(&event.kind)?
        ));
    }
    if let Some(next) = page.next_after {
        let more = if page.page_full {
            " (this page is full; more events may follow)"
        } else {
            ""
        };
        output.push_str(&format!("Next page: --after {next}{more}\n"));
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_plane::route_action;

    const FEED: Query<'static> = Query {
        stream: StreamArg::Feed,
        id: None,
        after: None,
        from: None,
        limit: 100,
    };

    fn of(stream: StreamArg, id: &'static str) -> Query<'static> {
        Query {
            stream,
            id: Some(id),
            ..FEED
        }
    }

    /// A stored event as the daemon serves it, private fields included.
    fn event(stream: (&str, &str), sequence: u64) -> Value {
        json!({
            "schemaVersion": "coven.automations.v1",
            "eventId": format!("evt-{}-{sequence}", stream.1),
            "stream": {"kind": stream.0, "id": stream.1},
            "sequence": sequence,
            "recordedAt": "2026-09-01T09:00:00.000Z",
            "observedAt": "2026-09-01T09:00:00.000Z",
            "producer": {"component": "coven-daemon", "instanceId": "private-instance"},
            "causation": {"adoptionKey": "adopt:private-key"},
            "automationId": "routine-a",
            "kind": "definition.created",
            "summary": "private-summary",
            "payload": {"revision": 1, "failure": "private-failure-text"},
            "privacy": {"classification": "operational", "retention": {"classification": "standard"}},
            "sessionId": "private-session",
            "leaseOwner": "private-lease-owner",
        })
    }

    fn response(stream: (&str, &str), after: Value, events: Vec<Value>, next: Value) -> Value {
        json!({"ok": true, "accepted": true, "status": "completed", "action": ACTION,
            "result": {"stream": {"kind": stream.0, "id": stream.1}, "after": after,
                "events": events, "nextAfter": next, "checkpoint": "ecp-private-checkpoint",
                "checkpointExpiresAt": "2026-09-02T09:00:00.000Z"}})
    }

    fn feed_page() -> Value {
        response(
            ("feed", "all"),
            Value::Null,
            vec![event(("automation", "a"), 0), event(("automation", "b"), 0)],
            json!(1),
        )
    }

    fn stream_page() -> Value {
        response(
            ("automation", "a"),
            json!(3),
            vec![event(("automation", "a"), 4), event(("automation", "a"), 5)],
            json!(5),
        )
    }

    fn refused(response: &Value, query: &Query<'_>) -> String {
        match project(response, query) {
            Ok(_) => panic!("accepted an invalid page"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn a_query_builds_the_daemon_request() {
        assert_eq!(
            request(&FEED).unwrap(),
            json!({"action": ACTION, "stream": {"kind": "feed", "id": "all"}, "limit": 100})
        );
        assert_eq!(
            request(&Query {
                after: Some(7),
                limit: 2,
                ..of(StreamArg::Run, "run-1")
            })
            .unwrap(),
            json!({"action": ACTION, "stream": {"kind": "run", "id": "run-1"}, "after": 7, "limit": 2})
        );
        assert_eq!(
            request(&Query {
                from: Some("2026-09-01T09:00:00Z"),
                ..of(StreamArg::Occurrence, "occ-1")
            })
            .unwrap(),
            json!({"action": ACTION, "stream": {"kind": "occurrence", "id": "occ-1"},
                "from": "2026-09-01T09:00:00Z", "limit": 100})
        );
    }

    #[test]
    fn invalid_arguments_are_refused_before_any_request() {
        let too_long = "a".repeat(321);
        for (name, query) in [
            (
                "after with from",
                Query {
                    after: Some(1),
                    from: Some("2026-09-01T09:00:00Z"),
                    ..FEED
                },
            ),
            ("limit 0", Query { limit: 0, ..FEED }),
            (
                "limit 1001",
                Query {
                    limit: 1001,
                    ..FEED
                },
            ),
            (
                "a stream without its id",
                Query {
                    stream: StreamArg::Run,
                    ..FEED
                },
            ),
            (
                "an id with the feed",
                Query {
                    id: Some("all"),
                    ..FEED
                },
            ),
            (
                "a control character in the id",
                of(StreamArg::Automation, "a\u{1b}[2J"),
            ),
            ("an empty id", of(StreamArg::Automation, "")),
            (
                "an id past the contract's length",
                Query {
                    id: Some(&too_long),
                    ..of(StreamArg::Automation, "a")
                },
            ),
            (
                "a time that is not RFC 3339",
                Query {
                    from: Some("yesterday"),
                    ..FEED
                },
            ),
            (
                "a cursor past the largest safe integer",
                Query {
                    after: Some(CURSOR_MAX + 1),
                    ..FEED
                },
            ),
        ] {
            match request(&query) {
                Ok(_) => panic!("accepted {name}"),
                Err(error) => assert_eq!(error.to_string(), ARGUMENTS_INVALID, "{name}"),
            }
        }
    }

    #[test]
    fn a_page_carries_only_public_fields_in_both_formats() {
        let page = project(&feed_page(), &FEED).unwrap();
        assert_eq!(
            serde_json::to_value(&page).unwrap(),
            json!({"schemaVersion": SCHEMA, "stream": {"kind": "feed", "id": "all"},
                "after": null, "nextAfter": 1, "pageFull": false,
                "events": [
                    {"eventId": "evt-a-0", "stream": {"kind": "automation", "id": "a"},
                     "sequence": 0, "recordedAt": "2026-09-01T09:00:00.000Z",
                     "kind": "definition.created", "automationId": "routine-a"},
                    {"eventId": "evt-b-0", "stream": {"kind": "automation", "id": "b"},
                     "sequence": 0, "recordedAt": "2026-09-01T09:00:00.000Z",
                     "kind": "definition.created", "automationId": "routine-a"}]})
        );
        for as_json in [true, false] {
            let output = render(&page, as_json).unwrap();
            assert!(output.contains("evt-a-0") || !as_json, "{output}");
            assert!(output.contains("definition.created"), "{output}");
            assert!(!output.contains("private"), "{output}");
            assert!(!output.contains("adopt:"), "{output}");
            assert!(!output.contains("ecp-"), "{output}");
        }
    }

    #[test]
    fn json_output_is_the_checked_page_and_nothing_else() {
        let page = project(&feed_page(), &FEED).unwrap();
        let output = render(&page, true).unwrap();
        assert!(output.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&output).unwrap(),
            serde_json::to_value(&page).unwrap()
        );
    }

    #[test]
    fn human_output_lists_each_event_and_ends_with_the_next_cursor() {
        let query = Query {
            after: Some(3),
            limit: 2,
            ..of(StreamArg::Automation, "a")
        };
        let output = render(&project(&stream_page(), &query).unwrap(), false).unwrap();
        assert_eq!(
            output,
            "Automations events (owner-local): automation a\n\
             SEQUENCE  RECORDED  STREAM  EVENT\n\
             4  2026-09-01T09:00:00.000Z  automation:a  definition.created\n\
             5  2026-09-01T09:00:00.000Z  automation:a  definition.created\n\
             Next page: --after 5 (this page is full; more events may follow)\n"
        );
    }

    #[test]
    fn human_output_says_when_a_page_is_empty() {
        let query = Query {
            after: Some(5),
            ..of(StreamArg::Automation, "a")
        };
        let empty = response(("automation", "a"), json!(5), vec![], json!(5));
        assert_eq!(
            render(&project(&empty, &query).unwrap(), false).unwrap(),
            "Automations events (owner-local): automation a\n\
             No events after cursor 5.\n\
             Next page: --after 5\n"
        );
        let never = response(("feed", "all"), Value::Null, vec![], Value::Null);
        assert_eq!(
            render(&project(&never, &FEED).unwrap(), false).unwrap(),
            "Automations events (owner-local): feed all\nNo events.\n"
        );
    }

    #[test]
    fn a_response_that_is_not_this_read_completed_is_refused() {
        for (pointer, value) in [
            ("/ok", json!(false)),
            ("/accepted", json!(false)),
            ("/status", json!("rejected")),
            ("/action", json!("coven.automations.events.subscribe.v1")),
            ("/event", json!({"private": "event"})),
            ("/result", json!("private-result")),
        ] {
            let mut response = feed_page();
            *response.pointer_mut(pointer).unwrap_or(&mut json!(null)) = value.clone();
            if pointer == "/event" {
                response["event"] = value;
            }
            assert_eq!(refused(&response, &FEED), RESPONSE_INVALID, "{pointer}");
        }
    }

    #[test]
    fn a_page_that_disagrees_with_the_request_is_refused() {
        let query = Query {
            after: Some(3),
            limit: 2,
            ..of(StreamArg::Automation, "a")
        };
        assert!(project(&stream_page(), &query).is_ok());
        for (name, pointer, value) in [
            ("another stream's page", "/result/stream/id", json!("b")),
            ("another kind's page", "/result/stream/kind", json!("run")),
            ("another cursor's page", "/result/after", json!(2)),
            ("a page with no cursor", "/result/after", Value::Null),
            (
                "more events than the limit",
                "/result/events",
                json!([
                    event(("automation", "a"), 4),
                    event(("automation", "a"), 5),
                    event(("automation", "a"), 6)
                ]),
            ),
            (
                "an event from another stream",
                "/result/events/1/stream/id",
                json!("b"),
            ),
            (
                "an event at the cursor",
                "/result/events/0/sequence",
                json!(3),
            ),
            ("events out of order", "/result/events/1/sequence", json!(4)),
            (
                "a next cursor behind the last event",
                "/result/nextAfter",
                json!(4),
            ),
            (
                "a next cursor ahead of the last event",
                "/result/nextAfter",
                json!(9),
            ),
            ("no next cursor", "/result/nextAfter", Value::Null),
            (
                "a cursor past the largest safe integer",
                "/result/nextAfter",
                json!(CURSOR_MAX + 1),
            ),
            (
                "an unknown event kind",
                "/result/events/0/kind",
                json!("private.kind"),
            ),
            (
                "a time that is not RFC 3339",
                "/result/events/0/recordedAt",
                json!("private-clock"),
            ),
            (
                "a control character in an id",
                "/result/events/0/eventId",
                json!("evt\u{1b}[2J"),
            ),
            (
                "a control character in a subject id",
                "/result/events/0/automationId",
                json!("a\nb"),
            ),
            (
                "an unknown stream kind",
                "/result/events/0/stream/kind",
                json!("private"),
            ),
        ] {
            let mut response = stream_page();
            *response.pointer_mut(pointer).unwrap() = value;
            assert_eq!(refused(&response, &query), RESPONSE_INVALID, "{name}");
        }
    }

    #[test]
    fn a_feed_page_that_cannot_follow_its_cursor_is_refused() {
        assert!(project(&feed_page(), &FEED).is_ok());
        for (name, pointer, value) in [
            (
                "a next cursor short of the page",
                "/result/nextAfter",
                json!(0),
            ),
            ("no next cursor", "/result/nextAfter", Value::Null),
        ] {
            let mut response = feed_page();
            *response.pointer_mut(pointer).unwrap() = value;
            assert_eq!(refused(&response, &FEED), RESPONSE_INVALID, "{name}");
        }
        let moved = response(("feed", "all"), json!(4), vec![], json!(6));
        assert_eq!(
            refused(
                &moved,
                &Query {
                    after: Some(4),
                    ..FEED
                }
            ),
            RESPONSE_INVALID,
            "an empty page that moves the cursor"
        );
    }

    #[test]
    fn typed_refusals_map_to_fixed_messages() {
        let body = |action: &str, code: &str| {
            serde_json::to_vec(
                &json!({"ok": false, "accepted": false, "status": "rejected",
                "action": action, "reason": "private-reason /private/path/store.sqlite",
                "error": {"code": code, "message": "private-reason"}}),
            )
            .unwrap()
        };
        assert_eq!(
            known_refusal(410, &body(ACTION, "CURSOR_EXPIRED")),
            Some(
                "the cursor is older than the events the daemon still holds; start again with \
                 `--from <time>` or without `--after`"
            )
        );
        assert_eq!(
            known_refusal(403, &body(ACTION, "AUTHORITY_REQUIRED")),
            Some("automation event reads require owner-local daemon IPC")
        );
        assert_eq!(
            known_refusal(400, &body(ACTION, "VALIDATION_FAILED")),
            Some("the daemon refused the event read as invalid")
        );
        // A code under another status, another action's refusal and an
        // unknown code fall back to the status alone.
        assert_eq!(known_refusal(500, &body(ACTION, "CURSOR_EXPIRED")), None);
        assert_eq!(
            known_refusal(410, &body("coven.automations.other", "CURSOR_EXPIRED")),
            None
        );
        assert_eq!(known_refusal(500, &body(ACTION, "INTERNAL")), None);
        assert_eq!(known_refusal(410, b"private text, not JSON"), None);
    }

    /// A store with three paused routines, so the feed holds at least three
    /// events and each routine has its own stream.
    fn store() -> (tempfile::TempDir, rusqlite::Connection) {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("store.sqlite");
        crate::store::initialize_store(&path).unwrap();
        let conn = crate::store::open_store(&path).unwrap();
        for id in ["routine-a", "routine-b", "routine-c"] {
            let (status, _) = route_action(
                json!({
                    "action": "coven.automations.definition.create.v1",
                    "adoptionKey": format!("adopt:create:{id}:0001"),
                    "definition": {
                        "schemaVersion": 1, "id": id, "name": "Events view",
                        "status": "PAUSED", "rrule": "FREQ=DAILY;BYHOUR=9",
                        "timezone": "utc", "misfire": "latest", "overlap": "forbid",
                        "timeoutMinutes": 30, "runtime": "coven-code",
                        "prompt": "private-prompt-text"
                    },
                }),
                &conn,
                &crate::api::NoopSessionRuntime,
            );
            assert_eq!(status, 200);
        }
        (temp, conn)
    }

    /// One command's read against the daemon's own handler: the request this
    /// command builds, routed as the owner, then checked as its answer.
    fn read(conn: &rusqlite::Connection, query: &Query<'_>) -> Value {
        let (status, response) = route_action(
            request(query).unwrap(),
            conn,
            &crate::api::NoopSessionRuntime,
        );
        assert_eq!(status, 200);
        let page = project(&serde_json::to_value(response).unwrap(), query).unwrap();
        serde_json::to_value(page).unwrap()
    }

    fn ids(page: &Value) -> Vec<String> {
        page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["eventId"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn two_pages_of_the_feed_join_without_a_gap_or_a_repeat() {
        let (_temp, conn) = store();
        let whole = ids(&read(&conn, &FEED));
        assert!(whole.len() >= 3);
        let mut joined = Vec::new();
        let mut after = None;
        loop {
            let page = read(
                &conn,
                &Query {
                    after,
                    limit: 2,
                    ..FEED
                },
            );
            let events = ids(&page);
            assert_eq!(page["pageFull"], events.len() == 2);
            if events.is_empty() {
                break;
            }
            joined.extend(events);
            after = page["nextAfter"].as_u64();
            assert!(after.is_some());
        }
        assert_eq!(joined, whole);
    }

    #[test]
    fn a_stream_read_returns_only_that_stream() {
        let (_temp, conn) = store();
        let page = read(&conn, &of(StreamArg::Automation, "routine-b"));
        let events = page["events"].as_array().unwrap();
        assert!(!events.is_empty());
        assert!(events
            .iter()
            .all(|event| event["stream"] == json!({"kind": "automation", "id": "routine-b"})));
        assert!(!page.to_string().contains("private-prompt-text"));
    }

    #[test]
    fn unknown_streams_fail_without_writing_checkpoints() {
        let (_temp, conn) = store();
        conn.execute_batch("INSERT INTO automation_event_checkpoints
            (checkpoint, stream_kind, stream_id, after_sequence, issued_at, expires_at)
            VALUES ('orphan', 'run', 'missing', -1, '2025-01-01T00:00:00Z', '2025-01-02T00:00:00Z')").unwrap();
        let before = tables(&conn);
        for query in [
            of(StreamArg::Automation, "missing"),
            of(StreamArg::Occurrence, "routine-a"),
            Query {
                after: Some(3),
                ..of(StreamArg::Run, "missing")
            },
            Query {
                from: Some("2026-09-01T09:00:00Z"),
                ..of(StreamArg::Run, "missing")
            },
        ] {
            let (status, response) = route_action(
                request(&query).unwrap(),
                &conn,
                &crate::api::NoopSessionRuntime,
            );
            assert_eq!(status, 404);
            assert_eq!(
                known_refusal(status, &serde_json::to_vec(&response).unwrap()),
                Some("automation event stream not found")
            );
            assert!(serde_json::to_value(response).unwrap()["result"].is_null());
            assert_eq!(tables(&conn), before);
        }
    }

    #[test]
    fn not_found_requires_the_expected_action_and_status() {
        let body = |action| {
            serde_json::to_vec(
                &json!({"action":action, "error":{"code":"NOT_FOUND","message":"private-path"}}),
            )
            .unwrap()
        };
        assert_eq!(
            known_refusal(404, &body(ACTION)),
            Some("automation event stream not found")
        );
        assert_eq!(known_refusal(400, &body(ACTION)), None);
        assert_eq!(known_refusal(404, &body("other")), None);
    }

    fn seed_entities(conn: &rusqlite::Connection) {
        conn.execute_batch(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT 'occ-1', id, revision, definition_digest,
                    '2026-09-01T09:00:00.000Z', 'scheduled', 'planned', 1,
                    '2026-09-01T09:00:00.000Z', '2026-09-01T09:00:00.000Z'
             FROM automation_definitions WHERE id = 'routine-a';
             INSERT INTO automation_runs
                (id, automation_id, automation_revision, definition_digest, occurrence_id,
                 runtime, status, started_at, timeout_at)
             SELECT 'run-1', automation_id, automation_revision,
                    definition_digest, id, 'coven-code', 'running',
                    '2026-09-01T09:00:00.000Z', NULL
             FROM automation_occurrences WHERE id = 'occ-1';",
        )
        .unwrap();
    }

    #[test]
    fn run_and_occurrence_pages_end_at_their_own_cursors() {
        let (_temp, conn) = store();
        seed_entities(&conn);
        for query in [
            of(StreamArg::Occurrence, "occ-1"),
            of(StreamArg::Run, "run-1"),
        ] {
            let page = read(&conn, &query);
            assert_eq!(ids(&page).len(), 1);
            assert_eq!(page["nextAfter"], 0);
            let tail = read(
                &conn,
                &Query {
                    after: Some(0),
                    ..query
                },
            );
            assert_eq!(tail["events"], json!([]));
            assert_eq!(tail["nextAfter"], 0);
        }
    }

    #[test]
    fn legacy_entities_without_history_are_known_before_their_first_event() {
        let (_temp, conn) = store();
        // Simulate rows predating transition triggers. The event migration
        // deliberately does not invent transitions for these entities.
        conn.execute_batch(
            "DROP TRIGGER automation_occurrence_transition_created;
                            DROP TRIGGER automation_run_transition_created;",
        )
        .unwrap();
        seed_entities(&conn);
        let raw = crate::automations::store::get_definition(&conn, "routine-a")
            .unwrap()
            .unwrap()
            .definition_json;
        let mut definition: crate::automations::definition::RoutineDefinition =
            serde_json::from_str(&raw).unwrap();
        definition.id = "older".to_owned();
        crate::automations::store::insert_definition(&conn, &definition).unwrap();
        for query in [
            of(StreamArg::Automation, "older"),
            of(StreamArg::Occurrence, "occ-1"),
            of(StreamArg::Run, "run-1"),
        ] {
            let page = read(&conn, &query);
            assert_eq!(page["events"], json!([]));
            assert_eq!(page["nextAfter"], Value::Null);
        }
    }

    #[test]
    fn an_empty_or_retained_stream_head_is_known_and_still_enforces_retention() {
        let (_temp, conn) = store();
        conn.execute_batch(
            "INSERT INTO automation_event_stream_heads
                (stream_kind, stream_id, next_sequence, earliest_sequence, updated_at)
            VALUES ('run', 'empty', 0, 0, '2026-01-01T00:00:00Z'),
                   ('run', 'retained', 5, 5, '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        let empty = read(
            &conn,
            &Query {
                from: Some("2030-01-01T00:00:00Z"),
                ..of(StreamArg::Run, "empty")
            },
        );
        assert_eq!(empty["events"], json!([]));
        assert_eq!(empty["nextAfter"], Value::Null);
        let retained = of(StreamArg::Run, "retained");
        let tail = read(
            &conn,
            &Query {
                after: Some(4),
                ..retained
            },
        );
        assert_eq!(tail["events"], json!([]));
        assert_eq!(tail["nextAfter"], 4);
        let (status, response) = route_action(
            request(&Query {
                after: Some(3),
                ..retained
            })
            .unwrap(),
            &conn,
            &crate::api::NoopSessionRuntime,
        );
        assert_eq!(status, 410);
        assert_eq!(response.error.unwrap()["code"], "CURSOR_EXPIRED");
    }

    #[test]
    fn invalid_queries_still_fail_validation_and_subscriptions_can_precede_events() {
        let (_temp, conn) = store();
        let stream = json!({"kind":"run","id":"pending"});
        for payload in [
            json!({"action":ACTION,"stream":stream,"after":1,"from":"2026-09-01T00:00:00Z"}),
            json!({"action":ACTION,"stream":{"kind":"feed","id":"pending"}}),
        ] {
            let (status, response) = route_action(payload, &conn, &crate::api::NoopSessionRuntime);
            assert_eq!(status, 400);
            assert_eq!(response.error.unwrap()["code"], "VALIDATION_FAILED");
        }
        let mut subscribe =
            json!({"action":"coven.automations.events.subscribe.v1","stream":stream});
        let (status, response) =
            route_action(subscribe.clone(), &conn, &crate::api::NoopSessionRuntime);
        assert_eq!(status, 200);
        subscribe["checkpoint"] = response.result.unwrap()["checkpoint"].clone();
        let (status, response) = route_action(subscribe, &conn, &crate::api::NoopSessionRuntime);
        assert_eq!(status, 200);
        assert_eq!(response.result.unwrap()["events"], json!([]));
    }

    /// Every table's rows, to tell which tables a read changed.
    fn tables(conn: &rusqlite::Connection) -> std::collections::BTreeMap<String, String> {
        let names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
            .into_iter()
            .map(|name| {
                // Some tables have no rowid to order by, so the rows are
                // sorted as text.
                let mut statement = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
                let columns = statement.column_count();
                let mut rows: Vec<String> = statement
                    .query_map([], |row| {
                        (0..columns)
                            .map(|column| row.get::<_, rusqlite::types::Value>(column))
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .map(|row| format!("{row:?}"))
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<_>>()
                    .unwrap();
                rows.sort();
                (name, rows.join("\n"))
            })
            .collect()
    }

    #[test]
    fn a_read_changes_no_table_but_the_daemons_checkpoint_ledger() {
        let (_temp, conn) = store();
        conn.execute_batch(
            "WITH RECURSIVE expired(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM expired WHERE n < 102)
             INSERT INTO automation_event_checkpoints
             SELECT 'old-' || n, 'feed', 'all', -1, '2024-12-31T00:00:00Z',
                    strftime('%Y-%m-%dT%H:%M:%fZ', '2025-01-01', '+' || n || ' minutes')
             FROM expired;
             INSERT INTO automation_event_checkpoints VALUES
             ('recent', 'feed', 'all', -1, 'yesterday', strftime('%Y-%m-%dT%H:%M:%fZ','now','-1 day')),
             ('live', 'feed', 'all', -1, 'today', strftime('%Y-%m-%dT%H:%M:%fZ','now','+1 day'));"
        ).unwrap();
        let before = tables(&conn);
        read(&conn, &FEED);
        let counts: (i64, i64, i64) = conn.query_row(
            "SELECT COUNT(*), SUM(checkpoint IN ('old-101','old-102','recent','live')),
                    SUM(checkpoint LIKE 'ecp%' AND unixepoch(expires_at) - unixepoch(issued_at) = 86400)
             FROM automation_event_checkpoints",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(counts, (5, 4, 1));
        let after = tables(&conn);
        let changed: Vec<&String> = before
            .keys()
            .filter(|name| before[*name] != after[*name])
            .collect();
        assert_eq!(changed, ["automation_event_checkpoints"]);
        assert_eq!(before.len(), after.len());
    }

    #[test]
    fn an_expired_cursor_gets_the_fixed_restart_message() {
        let (_temp, conn) = store();
        conn.execute(
            "UPDATE automation_event_stream_heads SET earliest_sequence = 1
             WHERE stream_kind = 'automation' AND stream_id = 'routine-a'",
            [],
        )
        .unwrap();
        let (status, response) = route_action(
            request(&of(StreamArg::Automation, "routine-a")).unwrap(),
            &conn,
            &crate::api::NoopSessionRuntime,
        );
        let message = known_refusal(status, &serde_json::to_vec(&response).unwrap());
        assert!(message.is_some_and(|message| message.contains("`--from <time>`")));
    }

    #[test]
    fn a_caller_off_owner_local_ipc_gets_the_fixed_authority_message() {
        // The daemon refuses this read by transport, before it opens the store.
        let (status, response) = crate::control_plane::automation_transport_rejection(
            &request(&FEED).unwrap(),
            crate::request_authority::RequestAuthority::Tcp,
        )
        .expect("loopback TCP may not read events");
        assert_eq!(
            known_refusal(status, &serde_json::to_vec(&response).unwrap()),
            Some("automation event reads require owner-local daemon IPC")
        );
    }
}
