//! Daemon-written attribution evidence for session events (coven#1962).
//!
//! The normative text is "Familiar reply attribution and continuation" in
//! `specs/coven-session-artifacts/TECH.md`. This module owns the durable
//! half: one immutable `event_attributions` row per request, reply, summary
//! and execution-record event, written in the same transaction as the event.
//!
//! A row records what the daemon observed when it stored the event: the
//! owning session, the role the event plays, the request the reply answers
//! and a digest of the payload as stored. It is execution evidence only. The
//! author is the session's launch-time binding; nothing here authenticates a
//! principal (that belongs to coven#1237).
//!
//! Rows deliberately carry no foreign key to `events`, so retention pruning
//! leaves the evidence behind and a pruned reply resolves as unavailable
//! instead of unknown. Events written before this table existed have no row
//! and never gain one: they stay readable and carry no verified claim.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::automations::contract::sha256_hex;

/// Named contract advertised in health and carried by every reference.
pub(crate) const CONTRACT: &str = "coven.reply_attribution.v1";

pub(crate) const EVENT_ATTRIBUTIONS_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS event_attributions (
        event_id TEXT PRIMARY KEY NOT NULL,
        session_id TEXT NOT NULL,
        role TEXT NOT NULL CHECK (role IN ('request', 'reply', 'summary', 'receipt')),
        request_event_id TEXT,
        content_digest TEXT NOT NULL CHECK (
            length(content_digest) = 64
            AND content_digest NOT GLOB '*[^0-9a-f]*'
        ),
        recorded_at TEXT NOT NULL,
        CHECK (role = 'reply' OR request_event_id IS NULL),
        FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
    );

    CREATE INDEX IF NOT EXISTS idx_event_attributions_session
        ON event_attributions(session_id);

    -- A reply names the latest request of its session. Without this partial
    -- index that lookup would walk every output row of a long turn.
    CREATE INDEX IF NOT EXISTS idx_events_session_input
        ON events(session_id) WHERE kind = 'input';

    CREATE TRIGGER IF NOT EXISTS event_attributions_no_update
    BEFORE UPDATE ON event_attributions
    BEGIN
        SELECT RAISE(ABORT, 'event attributions are immutable');
    END;
";

/// The part an attributed event plays in an exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EventRole {
    /// An `input` event: the request a later reply answers.
    Request,
    /// An `output` event: text the session's process produced.
    Reply,
    /// A `cast.summary` event: a summary of the session, never the reply.
    Summary,
    /// An `exit` or `kill` event: the daemon's own record of an execution
    /// and its observed result. The only evidence an action claim accepts.
    Receipt,
}

impl EventRole {
    pub(crate) fn for_kind(kind: &str) -> Option<Self> {
        match kind {
            "input" => Some(Self::Request),
            "output" => Some(Self::Reply),
            "cast.summary" => Some(Self::Summary),
            "exit" | "kill" => Some(Self::Receipt),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Reply => "reply",
            Self::Summary => "summary",
            Self::Receipt => "receipt",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "request" => Some(Self::Request),
            "reply" => Some(Self::Reply),
            "summary" => Some(Self::Summary),
            "receipt" => Some(Self::Receipt),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventAttribution {
    pub(crate) event_id: String,
    pub(crate) session_id: String,
    pub(crate) role: EventRole,
    /// For a reply, the request it answers. `None` means the launch prompt.
    pub(crate) request_event_id: Option<String>,
    pub(crate) content_digest: String,
    pub(crate) recorded_at: String,
}

/// Digest of an event payload exactly as it is stored (after redaction).
pub(crate) fn content_digest(stored_payload_json: &str) -> String {
    sha256_hex(stored_payload_json.as_bytes())
}

/// Record the daemon's evidence for one event it just stored. Called from the
/// single event insert path, on the same connection and transaction, so an
/// event and its attribution commit or roll back together. Event kinds that
/// play no part in an exchange record nothing.
pub(crate) fn record_event_attribution(
    conn: &Connection,
    event_id: &str,
    session_id: &str,
    kind: &str,
    stored_payload_json: &str,
    recorded_at: &str,
) -> Result<()> {
    let Some(role) = EventRole::for_kind(kind) else {
        return Ok(());
    };
    let mut statement = conn
        .prepare_cached(
            "INSERT INTO event_attributions (
                event_id, session_id, role, request_event_id, content_digest, recorded_at
             ) VALUES (
                ?1, ?2, ?3,
                CASE WHEN ?3 = 'reply' THEN (
                    SELECT id FROM events
                    WHERE session_id = ?2 AND kind = 'input' AND id != ?1
                    ORDER BY rowid DESC
                    LIMIT 1
                ) END,
                ?4, ?5
             )",
        )
        .context("failed to prepare event attribution insert")?;
    statement
        .execute(params![
            event_id,
            session_id,
            role.as_str(),
            content_digest(stored_payload_json),
            recorded_at,
        ])
        .with_context(|| format!("failed to record attribution for event {event_id}"))?;
    Ok(())
}

pub(crate) fn get_event_attribution(
    conn: &Connection,
    event_id: &str,
) -> Result<Option<EventAttribution>> {
    conn.query_row(
        "SELECT event_id, session_id, role, request_event_id, content_digest, recorded_at
         FROM event_attributions
         WHERE event_id = ?1",
        params![event_id],
        |row| {
            let role: String = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                role,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
            ))
        },
    )
    .optional()
    .with_context(|| format!("failed to read attribution for event {event_id}"))?
    .map(
        |(event_id, session_id, role, request_event_id, content_digest, recorded_at)| {
            let role = EventRole::parse(&role)
                .with_context(|| format!("event {event_id} has unknown attribution role"))?;
            Ok(EventAttribution {
                event_id,
                session_id,
                role,
                request_event_id,
                content_digest,
                recorded_at,
            })
        },
    )
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{self, EventRecord, SessionRecord};

    fn session(id: &str) -> SessionRecord {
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
            conversation_id: Some("conversation-1".to_string()),
            familiar_id: Some("nova".to_string()),
            execution_binding: None,
            labels: Vec::new(),
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        }
    }

    fn event(id: &str, session_id: &str, kind: &str, payload: &str) -> EventRecord {
        EventRecord {
            seq: 0,
            id: id.to_string(),
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            payload_json: payload.to_string(),
            created_at: "2026-12-09T00:00:01Z".to_string(),
        }
    }

    fn store_with_session() -> Result<(tempfile::TempDir, Connection)> {
        let home = tempfile::tempdir()?;
        let conn = store::open_store(&home.path().join(crate::STORE_FILE_NAME))?;
        store::insert_session(&conn, &session("s-1"))?;
        Ok((home, conn))
    }

    fn stored_payload(conn: &Connection, event_id: &str) -> Result<String> {
        Ok(conn.query_row(
            "SELECT payload_json FROM events WHERE id = ?1",
            params![event_id],
            |row| row.get(0),
        )?)
    }

    #[test]
    fn a_reply_records_its_digest_and_the_request_it_answers() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_event(&conn, &event("ask-1", "s-1", "input", r#"{"data":"hi"}"#))?;
        store::insert_event(&conn, &event("ask-2", "s-1", "input", r#"{"data":"again"}"#))?;
        store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"hello"}"#))?;

        let reply = get_event_attribution(&conn, "reply-1")?.context("reply has no attribution")?;
        assert_eq!(reply.role, EventRole::Reply);
        assert_eq!(reply.session_id, "s-1");
        assert_eq!(reply.request_event_id.as_deref(), Some("ask-2"));
        assert_eq!(
            reply.content_digest,
            content_digest(&stored_payload(&conn, "reply-1")?)
        );

        let request = get_event_attribution(&conn, "ask-2")?.context("request has no attribution")?;
        assert_eq!(request.role, EventRole::Request);
        assert_eq!(request.request_event_id, None);
        Ok(())
    }

    #[test]
    fn a_reply_before_any_input_answers_the_launch() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"hello"}"#))?;

        let reply = get_event_attribution(&conn, "reply-1")?.context("reply has no attribution")?;
        assert_eq!(reply.request_event_id, None);
        Ok(())
    }

    #[test]
    fn a_request_from_another_session_is_never_the_parent() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_session(&conn, &session("s-2"))?;
        store::insert_event(&conn, &event("other-ask", "s-2", "input", r#"{"data":"x"}"#))?;
        store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"hello"}"#))?;

        let reply = get_event_attribution(&conn, "reply-1")?.context("reply has no attribution")?;
        assert_eq!(reply.request_event_id, None);
        Ok(())
    }

    #[test]
    fn the_digest_covers_the_payload_as_stored_after_redaction() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        // Built at run time so no secret-shaped literal sits in the source.
        let raw = format!(r#"{{"data":"token sk-ant-{}"}}"#, "c".repeat(40));
        let raw = raw.as_str();
        store::insert_event(&conn, &event("reply-1", "s-1", "output", raw))?;

        let stored = stored_payload(&conn, "reply-1")?;
        assert_ne!(stored, raw, "the fixture secret was not redacted");
        let reply = get_event_attribution(&conn, "reply-1")?.context("reply has no attribution")?;
        assert_eq!(reply.content_digest, content_digest(&stored));
        assert_ne!(reply.content_digest, content_digest(raw));
        Ok(())
    }

    #[test]
    fn summaries_and_execution_records_get_their_own_roles_and_other_kinds_record_nothing(
    ) -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_event(&conn, &event("sum-1", "s-1", "cast.summary", r#"{"text":"s"}"#))?;
        store::insert_event(&conn, &event("exit-1", "s-1", "exit", r#"{"status":"completed"}"#))?;
        store::insert_event(&conn, &event("kill-1", "s-1", "kill", r#"{"ok":true}"#))?;
        store::insert_event(&conn, &event("err-1", "s-1", "error", r#"{"message":"x"}"#))?;

        let summary = get_event_attribution(&conn, "sum-1")?.context("summary has no attribution")?;
        assert_eq!(summary.role, EventRole::Summary);
        for receipt in ["exit-1", "kill-1"] {
            let row = get_event_attribution(&conn, receipt)?.context("receipt has no row")?;
            assert_eq!(row.role, EventRole::Receipt, "{receipt}");
            assert_eq!(row.request_event_id, None, "{receipt}");
        }
        assert_eq!(get_event_attribution(&conn, "err-1")?, None);
        Ok(())
    }

    #[test]
    fn attribution_rows_cannot_be_rewritten() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"hello"}"#))?;

        let error = conn
            .execute(
                "UPDATE event_attributions SET content_digest = ?1 WHERE event_id = 'reply-1'",
                params!["0".repeat(64)],
            )
            .expect_err("an attribution row was rewritten");
        assert!(error.to_string().contains("immutable"), "{error}");
        Ok(())
    }

    #[test]
    fn an_event_written_before_the_table_existed_stays_readable_and_unattributed() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        // What an older daemon wrote: an event row and nothing else.
        conn.execute(
            "INSERT INTO events (id, session_id, kind, payload_json, created_at)
             VALUES ('old-1', 's-1', 'output', '{\"data\":\"old\"}', '2026-01-01T00:00:00Z')",
            [],
        )?;

        assert_eq!(get_event_attribution(&conn, "old-1")?, None);
        let events = store::list_events(&conn, "s-1")?;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "old-1");
        Ok(())
    }

    #[test]
    fn opening_an_older_store_adds_the_table_once_and_keeps_its_rows() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(crate::STORE_FILE_NAME);
        {
            let conn = store::open_store(&path)?;
            store::insert_session(&conn, &session("s-1"))?;
            store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"a"}"#))?;
            // Rewind to a store that predates attribution.
            conn.execute_batch(
                "DROP TRIGGER event_attributions_no_update;
                 DROP TABLE event_attributions;
                 DROP INDEX idx_events_session_input;",
            )?;
        }
        // A process opens a path once; a newer daemon's first open is what
        // upgrades it. Run that initialization twice to prove it is idempotent.
        store::initialize_store(&path)?;
        store::initialize_store(&path)?;
        let conn = store::open_store(&path)?;
        assert_eq!(get_event_attribution(&conn, "reply-1")?, None);
        store::insert_event(&conn, &event("reply-2", "s-1", "output", r#"{"data":"b"}"#))?;
        assert!(get_event_attribution(&conn, "reply-2")?.is_some());
        assert_eq!(store::list_events(&conn, "s-1")?.len(), 2);
        Ok(())
    }

    #[test]
    fn attribution_outlives_a_pruned_event_and_dies_with_its_session() -> Result<()> {
        let (_home, conn) = store_with_session()?;
        store::insert_event(&conn, &event("reply-1", "s-1", "output", r#"{"data":"hello"}"#))?;

        assert_eq!(store::prune_events_older_than(&conn, "2027-01-01T00:00:00Z")?, 1);
        assert!(get_event_attribution(&conn, "reply-1")?.is_some());

        conn.execute("DELETE FROM sessions WHERE id = 's-1'", [])?;
        assert_eq!(get_event_attribution(&conn, "reply-1")?, None);
        Ok(())
    }
}
