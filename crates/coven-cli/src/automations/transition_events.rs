//! Occurrence, run and attempt transition events (coven#1054).
//!
//! Each state change of an occurrence (`state`), run (`status`) or attempt
//! (`state`), including creation, appends one `*.transitioned` event to the
//! entity's stream. SQLite triggers write it, so the event commits or rolls
//! back with the state change at every write site, and no site can forget it.
//! A state written but not committed never publishes, and a committed state
//! always has its event.
//!
//! The triggers keep the bookkeeping `contract::events::append_event` keeps:
//! the stream head supplies the gapless sequence. Each event id is one random
//! 128-bit value, as Rust-built ids are, drawn into a single-row scratch table
//! so the column and the JSON read the same value (triggers cannot use CTEs,
//! and a repeated `randomblob()` may be evaluated twice). Optional id
//! fields are omitted unless they match the contract's identifier shape, so a
//! legacy row cannot make its stream unreadable.
//!
//! Occurrence events go on the occurrence stream; run and attempt events go on
//! the run stream, where receipts already land. History before these triggers
//! existed is not backfilled: a stream's first event may start mid-lifecycle.

use anyhow::{Context, Result};
use rusqlite::Connection;

struct Entity {
    trigger: &'static str,
    table: &'static str,
    state_column: &'static str,
    entity: &'static str,
    kind: &'static str,
    stream_kind: &'static str,
    stream_id: &'static str,
    automation_id: &'static str,
    occurrence_id: Option<&'static str>,
    run_id: Option<&'static str>,
    attempt_id: Option<&'static str>,
    attempt_number: Option<&'static str>,
    reason: &'static str,
}

const ENTITIES: [Entity; 3] = [
    Entity {
        trigger: "automation_occurrence_transition",
        table: "automation_occurrences",
        state_column: "state",
        entity: "occurrence",
        kind: "occurrence.transitioned",
        stream_kind: "occurrence",
        stream_id: "NEW.id",
        automation_id: "NEW.automation_id",
        occurrence_id: Some("NEW.id"),
        run_id: None,
        attempt_id: None,
        attempt_number: None,
        reason: "NEW.failure_reason",
    },
    Entity {
        trigger: "automation_run_transition",
        table: "automation_runs",
        state_column: "status",
        entity: "run",
        kind: "run.transitioned",
        stream_kind: "run",
        stream_id: "NEW.id",
        automation_id: "NEW.automation_id",
        occurrence_id: Some("NEW.occurrence_id"),
        run_id: Some("NEW.id"),
        attempt_id: None,
        attempt_number: None,
        reason: "NULL",
    },
    Entity {
        trigger: "automation_attempt_transition",
        table: "automation_attempts",
        state_column: "state",
        entity: "attempt",
        kind: "attempt.transitioned",
        stream_kind: "run",
        stream_id: "NEW.run_id",
        automation_id: "(SELECT automation_id FROM automation_runs WHERE id = NEW.run_id)",
        occurrence_id: Some("NEW.occurrence_id"),
        run_id: Some("NEW.run_id"),
        attempt_id: Some("NEW.id"),
        attempt_number: Some("NEW.attempt_number"),
        reason: "COALESCE(NULLIF(trim(NEW.state_reason), ''), NEW.failure_class)",
    },
];

/// SQL true when `value` is a contract identifier: alphanumeric first, then
/// `[A-Za-z0-9._-]`, at most `max` bytes.
fn identifier(value: &str, max: usize) -> String {
    format!(
        "({value} IS NOT NULL AND length(CAST({value} AS BLOB)) BETWEEN 1 AND {max} \
         AND substr({value}, 1, 1) GLOB '[A-Za-z0-9]' \
         AND {value} NOT GLOB '*[^A-Za-z0-9._-]*')"
    )
}

/// The trigger body appending one transition from `from` to the new state.
fn body(entity: &Entity, from: &str) -> String {
    let stream_kind = format!("'{}'", entity.stream_kind);
    let stream_id = entity.stream_id;
    let to = format!("substr(NEW.{}, 1, 32)", entity.state_column);
    let reason = format!(
        "substr(COALESCE(NULLIF(trim({}), ''), 'Coven recorded the {} state'), 1, 500)",
        entity.reason, entity.entity
    );
    let optional = [
        ("automationId", Some(entity.automation_id), 96),
        ("occurrenceId", entity.occurrence_id, 160),
        ("runId", entity.run_id, 160),
        ("attemptId", entity.attempt_id, 160),
    ];
    let ids = optional
        .iter()
        .filter_map(|(key, value, _)| value.map(|value| format!("'{key}', {value}")))
        .collect::<Vec<_>>()
        .join(", ");
    // json_remove ignores a path that does not exist, so each id field is
    // removed when its column is null or not a contract identifier.
    let removals = optional
        .iter()
        .filter_map(|(key, value, max)| {
            value.map(|value| {
                format!(
                    "CASE WHEN {} THEN '$.none' ELSE '$.{key}' END",
                    identifier(value, *max)
                )
            })
        })
        .collect::<Vec<_>>()
        .join(", ");
    let attempt_number = entity
        .attempt_number
        .map(|value| format!(", 'attemptNumber', {value}"))
        .unwrap_or_default();
    format!(
        "DELETE FROM automation_event_id_scratch;
         INSERT INTO automation_event_id_scratch (singleton, event_id)
         VALUES (1, 'evt' || lower(hex(randomblob(16))));
         INSERT INTO automation_event_stream_heads (
             stream_kind, stream_id, next_sequence, earliest_sequence, updated_at
         ) VALUES ({stream_kind}, {stream_id}, 0, 0, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
         ON CONFLICT(stream_kind, stream_id) DO NOTHING;
         INSERT INTO automation_events (
             feed_position, event_id, stream_kind, stream_id, sequence, recorded_at,
             recorded_at_millis, observed_at, event_json
         )
         SELECT p.position, s.event_id, {stream_kind}, {stream_id},
                h.next_sequence, p.at,
                CAST(strftime('%s', p.at) AS INTEGER) * 1000 + CAST(substr(p.at, 21, 3) AS INTEGER),
                p.at,
                json_remove(json_object(
                    'schemaVersion', 'coven.automations.v1',
                    'eventId', s.event_id,
                    'stream', json_object('kind', {stream_kind}, 'id', {stream_id}),
                    'sequence', h.next_sequence,
                    'recordedAt', p.at,
                    'observedAt', p.at,
                    'producer', json_object('component', 'coven-daemon', 'instanceId', 'local-authority'),
                    {ids},
                    'kind', '{kind}',
                    'summary', '{entity_name} ' || {to},
                    'payload', json_object(
                        'entity', '{entity_name}', 'from', {from}, 'to', {to}, 'reason', {reason}
                        {attempt_number}
                    ),
                    'privacy', json_object(
                        'classification', 'operational',
                        'retention', json_object('classification', 'standard')
                    )
                ), {removals})
         FROM (
             -- MAX sees rows earlier triggers in this statement inserted;
             -- sqlite_sequence is only written back when the statement ends,
             -- so a multi-row write would reuse one position. Events are
             -- append-only, so MAX + 1 never revisits a position.
             SELECT COALESCE((SELECT MAX(feed_position) FROM automation_events), 0) + 1 AS position,
                    strftime('%Y-%m-%dT%H:%M:%fZ', 'now') AS at
         ) AS p
         JOIN automation_event_id_scratch AS s ON s.singleton = 1
         JOIN automation_event_stream_heads AS h
           ON h.stream_kind = {stream_kind} AND h.stream_id = {stream_id};
         DELETE FROM automation_event_id_scratch;
         UPDATE automation_event_stream_heads
            SET next_sequence = next_sequence + 1,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
          WHERE stream_kind = {stream_kind} AND stream_id = {stream_id};",
        kind = entity.kind,
        entity_name = entity.entity,
    )
}

/// The trigger DDL for every entity: one on insert, one on a state change.
pub(crate) fn transition_trigger_sql() -> String {
    ENTITIES
        .iter()
        .map(|entity| {
            format!(
                "CREATE TRIGGER IF NOT EXISTS {trigger}_created
                 AFTER INSERT ON {table}
                 BEGIN
                 {created}
                 END;
                 CREATE TRIGGER IF NOT EXISTS {trigger}_changed
                 AFTER UPDATE OF {column} ON {table}
                 WHEN OLD.{column} IS NOT NEW.{column}
                 BEGIN
                 {changed}
                 END;",
                trigger = entity.trigger,
                table = entity.table,
                column = entity.state_column,
                created = body(entity, "'none'"),
                changed = body(
                    entity,
                    &format!("substr(OLD.{}, 1, 32)", entity.state_column)
                ),
            )
        })
        .collect()
}

/// Installs the transition triggers. Requires the occurrence, run, attempt and
/// event tables; idempotent.
pub(crate) fn ensure_transition_triggers(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS automation_event_id_scratch (
             singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
             event_id TEXT NOT NULL
         );",
    )
    .context("failed to create the automation event id scratch table")?;
    conn.execute_batch(&transition_trigger_sql())
        .context("failed to install automation transition event triggers")
}
