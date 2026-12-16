//! Owner-local subscription progress. Only the independent terminal receipt settles an attempt.
use super::*;
use crate::timestamp::UtcTime;
use rusqlite::OptionalExtension;
use serde::Serialize;

pub(super) const PAGE_PROFILE: &str = "psyche.automation.events.page.v1";
const KINDS: [&str; 3] = ["reserved", "result_available", "receipt_verified"];
const TABLE: &str = "coven_psyche_event_cursors_v1";
const DDL: &str = "CREATE TABLE coven_psyche_event_cursors_v1 (
    adoption_key TEXT PRIMARY KEY NOT NULL REFERENCES automation_psyche_invocations_v1(adoption_key),
    stream_id TEXT NOT NULL,
    sequence INTEGER NOT NULL CHECK(sequence BETWEEN 1 AND 3),
    epoch INTEGER NOT NULL CHECK(epoch >= 0),
    checksum TEXT NOT NULL
)";

#[derive(Deserialize, Serialize, PartialEq, Eq, Debug, Clone)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Cursor {
    stream_id: String,
    sequence: u8,
    epoch: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Stream {
    attempt_id: String,
    execution_id: String,
    producer_instance: String,
    invocation_key: String,
    request_digest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Event {
    stream_id: String,
    sequence: u8,
    kind: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Page {
    profile: String,
    stream: Stream,
    stream_id: String,
    after: u8,
    events: Vec<Event>,
    cursor: Cursor,
    has_more: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    status: String,
}

pub(super) fn decode_frame(bytes: &[u8]) -> std::result::Result<Value, &'static str> {
    if bytes.len() > 8192 {
        return Err("event frame too large");
    }
    // Deserialize typed objects directly from bytes to catch duplicate members before conversion to Value.
    if let Ok(page) = serde_json::from_slice::<Page>(bytes) {
        return serde_json::to_value(page).map_err(|_| "invalid event page");
    }
    let failure: Failure = serde_json::from_slice(bytes).map_err(|_| "invalid event frame")?;
    Ok(json!(failure))
}

pub(super) fn host_error(response: &Value) -> anyhow::Error {
    let code = match response["status"].as_str() {
        Some("cursor_expired") => ErrorCode::CursorExpired,
        Some("cursor_ahead") => ErrorCode::StreamOutOfOrder,
        Some("correlation_conflict") => ErrorCode::AdoptionReplayMismatch,
        Some("unsupported_event_profile") => ErrorCode::CapabilityUnsupported,
        Some("invalid_event_request") => ErrorCode::ValidationFailed,
        Some("not_found") => ErrorCode::NotFound,
        _ => ErrorCode::IllegalTransition,
    };
    refused(code, "Psyche refused the event subscription.")
}

fn schema_present(conn: &Connection) -> Result<bool> {
    let mut stmt = conn.prepare("SELECT type,name,sql FROM sqlite_schema WHERE lower(name)=?1 OR (lower(tbl_name)=?1 AND sql IS NOT NULL) ORDER BY name")?;
    let rows = stmt
        .query_map([TABLE], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.is_empty() {
        return Ok(false);
    }
    ensure!(
        rows.len() == 1 && rows[0].0 == "table" && rows[0].1 == TABLE && rows[0].2 == DDL,
        "unsupported event checkpoint schema"
    );
    Ok(true)
}

fn checkpoint(conn: &Connection, key: &str) -> Result<Option<Cursor>> {
    if !schema_present(conn)? {
        return Ok(None);
    }
    let row = conn
        .query_row(
            "SELECT stream_id, sequence, epoch, checksum
         FROM coven_psyche_event_cursors_v1 WHERE adoption_key = ?1",
            [key],
            |row| {
                let cursor = Cursor {
                    stream_id: row.get(0)?,
                    sequence: row.get(1)?,
                    epoch: row.get(2)?,
                };
                Ok((cursor, row.get::<_, String>(3)?))
            },
        )
        .optional()?;
    if let Some((cursor, sum)) = row {
        ensure!(
            (1..=3).contains(&cursor.sequence) && digest(&json!([key, cursor]))? == sum,
            "invalid stored event checkpoint"
        );
        return Ok(Some(cursor));
    }
    Ok(None)
}

fn epoch() -> Result<u32> {
    Ok(u32::try_from(UtcTime::now().timestamp().div_euclid(86400))?)
}

pub(super) fn poll(
    conn: &Connection,
    key: &str,
    execution: &str,
    limit: u8,
    reset: bool,
    exchange: impl FnOnce(&Value, &Value) -> Result<Value>,
) -> Result<Value> {
    if !(1..=8).contains(&limit)
        || !execution
            .strip_prefix("psyche-execution:")
            .is_some_and(|s| {
                s.len() == 26
                    && s.bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            })
    {
        return Err(refused(
            ErrorCode::ValidationFailed,
            "Invalid event subscription request.",
        ));
    }
    let packet = required_packet(conn, key)?;
    let inv = &packet["invocation"];
    let stream = json!({"attemptId":inv["attemptId"],"executionId":execution,"producerInstance":inv["producerInstance"],"invocationKey":inv["invocationKey"],"requestDigest":inv["requestDigest"]});
    let id = digest(&stream)?;
    let before = checkpoint(conn, key)?;
    if before.as_ref().is_some_and(|c| c.stream_id != id) {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "The checkpoint belongs to another execution.",
        ));
    }
    let now = epoch()?;
    let resume = before.as_ref().filter(|_| !reset);
    if resume.is_some_and(|c| c.epoch != now) {
        return Err(refused(
            ErrorCode::CursorExpired,
            "Reset the expired event cursor explicitly.",
        ));
    }
    // Replay the whole bounded v1 stream on reset to detect a restored host behind our retained prefix.
    let size = if reset { 8 } else { limit };
    let after = resume.map_or(0, |c| c.sequence);
    let query = json!({"profile":"psyche.automation.events.request.v1","executionId":execution,"cursor":resume,"limit":size});
    let page: Page = serde_json::from_value(exchange(&packet, &query)?)?;
    let end = usize::from(after) + page.events.len();
    if page.profile != PAGE_PROFILE {
        return Err(refused(
            ErrorCode::CapabilityUnsupported,
            "Unsupported event page version.",
        ));
    }
    if page.stream_id != id
        || serde_json::to_value(&page.stream)? != stream
        || page.cursor.stream_id != id
    {
        return Err(refused(
            ErrorCode::AdoptionReplayMismatch,
            "Foreign event stream.",
        ));
    }
    if page.cursor.epoch != now || now != epoch()? {
        return Err(refused(
            ErrorCode::CursorExpired,
            "Event cursor expired during the read.",
        ));
    }
    if page.after != after
        || !(1..=KINDS.len()).contains(&end)
        || end != usize::from(page.cursor.sequence)
        || page.events.len() > usize::from(size)
        || (page.has_more && (end == KINDS.len() || page.events.len() != usize::from(size)))
        || before
            .as_ref()
            .is_some_and(|c| c.sequence > page.cursor.sequence)
    {
        return Err(refused(
            ErrorCode::StreamOutOfOrder,
            "Event page does not extend the checkpoint.",
        ));
    }
    for (offset, event) in page.events.iter().enumerate() {
        let position = usize::from(after) + offset;
        if usize::from(event.sequence) != position + 1
            || event.kind != KINDS[position]
            || event.stream_id != id
        {
            return Err(refused(
                ErrorCode::StreamOutOfOrder,
                "Event sequence or kind differs from the original stream.",
            ));
        }
    }
    crate::store::durable_transaction(conn, || {
        ensure_same(&required_packet(conn, key)?, &packet)?;
        let current = checkpoint(conn, key)?;
        if current != before && current.as_ref() != Some(&page.cursor) {
            return Err(refused(
                ErrorCode::RevisionConflict,
                "Event checkpoint advanced concurrently. Resume the subscription.",
            ));
        }
        if current.as_ref() != Some(&page.cursor) {
            if !schema_present(conn)? {
                conn.execute_batch(DDL)?;
            }
            let cursor = &page.cursor;
            let sum = digest(&json!([key, cursor]))?;
            conn.execute(
                "INSERT INTO coven_psyche_event_cursors_v1 (adoption_key, stream_id, sequence, epoch, checksum)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(adoption_key) DO UPDATE SET
                    sequence = excluded.sequence, epoch = excluded.epoch, checksum = excluded.checksum",
                params![key, cursor.stream_id, cursor.sequence, cursor.epoch, sum],
            )?;
        }
        Ok(())
    })?;
    crate::store::durable_barrier(conn)?;
    Ok(json!({"checkpoint":page.cursor,"observations":&KINDS[..end],"hasMore":page.has_more}))
}
