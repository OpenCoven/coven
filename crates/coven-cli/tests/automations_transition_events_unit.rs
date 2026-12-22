use rusqlite::Connection;
use serde_json::{json, Value};

const SPEC_DIR: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../spec/coven-automations/v1"
);

fn store() -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    coven_cli::internal::initialize_store(&path).unwrap();
    let conn = coven_cli::internal::open_store(&path).unwrap();
    let definition = coven_cli::internal::definition::RoutineDefinition::from_json(&json!({
        "schemaVersion": 1, "id": "alpha", "name": "alpha", "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
        "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
        "prompt": "Do the thing."
    }))
    .unwrap();
    coven_cli::internal::automations_store::insert_definition(&conn, &definition).unwrap();
    (temp, conn)
}

/// Validates against the published event envelope, resolving every
/// sibling v1 schema offline.
fn envelope_validator() -> jsonschema::Validator {
    let mut registry = jsonschema::Registry::new();
    let mut event_schema = Value::Null;
    for entry in std::fs::read_dir(SPEC_DIR).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".schema.json") {
            continue;
        }
        let schema: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        if path.ends_with("event-envelope.schema.json") {
            event_schema = schema.clone();
        }
        let id = String::from(schema["$id"].as_str().unwrap());
        registry = registry.add(id, schema).unwrap();
    }
    let registry = registry.prepare().unwrap();
    jsonschema::draft202012::options()
        .with_registry(&registry)
        .offline()
        .build(&event_schema)
        .unwrap()
}

/// Every event of a stream, read through the typed contract reader and
/// checked against the published schema.
fn stream(conn: &Connection, kind: &str, id: &str) -> Vec<Value> {
    let page = coven_cli::internal::contract::events::read_events(
        conn,
        kind,
        id,
        None,
        None,
        100,
        "2026-10-01T00:00:00.000Z",
    )
    .unwrap();
    let validator = envelope_validator();
    page.events
        .iter()
        .map(|event| {
            let value = serde_json::to_value(event).unwrap();
            assert!(validator.is_valid(&value), "{value}");
            value
        })
        .collect()
}

fn transitions(events: &[Value]) -> Vec<(String, String, String, u64)> {
    events
        .iter()
        .map(|event| {
            (
                event["kind"].as_str().unwrap().to_owned(),
                event["payload"]["from"].as_str().unwrap().to_owned(),
                event["payload"]["to"].as_str().unwrap().to_owned(),
                event["sequence"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn insert_occurrence(conn: &Connection, id: &str) {
    conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT ?1, id, revision, definition_digest, '2026-10-01T09:00:00.000Z',
                    'scheduled', 'planned', 0, '2026-10-01T09:00:00.000Z', '2026-10-01T09:00:00.000Z'
             FROM automation_definitions WHERE id = 'alpha'",
            [id],
        )
        .unwrap();
}

fn set_state(conn: &Connection, id: &str, state: &str) {
    conn.execute(
        "UPDATE automation_occurrences SET state = ?2 WHERE id = ?1",
        [id, state],
    )
    .unwrap();
}

#[test]
fn occurrence_state_changes_publish_one_gapless_event_each() {
    let (_temp, conn) = store();
    insert_occurrence(&conn, "alpha-1");
    set_state(&conn, "alpha-1", "claimed");
    // A write that leaves the state alone publishes nothing.
    conn.execute(
        "UPDATE automation_occurrences SET lease_owner = 'scheduler-1' WHERE id = 'alpha-1'",
        [],
    )
    .unwrap();
    set_state(&conn, "alpha-1", "claimed");
    set_state(&conn, "alpha-1", "running");
    conn.execute(
        "UPDATE automation_occurrences SET state = 'failed', failure_reason = 'runtime exited 1'
             WHERE id = 'alpha-1'",
        [],
    )
    .unwrap();

    let events = stream(&conn, "occurrence", "alpha-1");
    assert_eq!(
        transitions(&events),
        vec![
            (
                "occurrence.transitioned".into(),
                "none".into(),
                "planned".into(),
                0
            ),
            (
                "occurrence.transitioned".into(),
                "planned".into(),
                "claimed".into(),
                1
            ),
            (
                "occurrence.transitioned".into(),
                "claimed".into(),
                "running".into(),
                2
            ),
            (
                "occurrence.transitioned".into(),
                "running".into(),
                "failed".into(),
                3
            ),
        ]
    );
    assert_eq!(events[3]["payload"]["reason"], "runtime exited 1");
    assert_eq!(events[0]["occurrenceId"], "alpha-1");
    assert_eq!(events[0]["automationId"], "alpha");
    let ids = events
        .iter()
        .map(|event| event["eventId"].as_str().unwrap().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(ids.len(), 4);
    assert_eq!(
        coven_cli::internal::contract::events::stream_head(&conn, "occurrence", "alpha-1").unwrap(),
        Some(3)
    );
}

#[test]
fn runs_and_attempts_publish_on_the_run_stream_with_rust_appends_interleaved() {
    let (_temp, conn) = store();
    insert_occurrence(&conn, "alpha-1");
    conn.execute(
            "INSERT INTO automation_runs
                (id, automation_id, occurrence_id, runtime, status, started_at)
             VALUES ('run-1', 'alpha', 'alpha-1', 'coven-code', 'running', '2026-10-01T09:00:00.000Z')",
            [],
        )
        .unwrap();
    conn.execute(
        "INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, dispatch_generation, state,
                 retry_classification, not_before, opened_at)
             VALUES ('attempt-run-1-1', 'run-1', 'alpha-1', 1, 'adopt:attempt-run-1-1', 1, 0,
                     'adopted', 'initial', '2026-10-01T09:00:00.000Z', '2026-10-01T09:00:00.000Z')",
        [],
    )
    .unwrap();
    conn.execute(
        "UPDATE automation_attempts SET state = 'started' WHERE id = 'attempt-run-1-1'",
        [],
    )
    .unwrap();
    // A Rust append reads the head the triggers advanced.
    let head = coven_cli::internal::contract::events::stream_head(&conn, "run", "run-1")
        .unwrap()
        .unwrap();
    assert_eq!(head, 2);
    conn.execute(
        "UPDATE automation_runs SET status = 'succeeded', finished_at = '2026-10-01T09:05:00.000Z'
             WHERE id = 'run-1'",
        [],
    )
    .unwrap();

    let events = stream(&conn, "run", "run-1");
    assert_eq!(
        transitions(&events),
        vec![
            (
                "run.transitioned".into(),
                "none".into(),
                "running".into(),
                0
            ),
            (
                "attempt.transitioned".into(),
                "none".into(),
                "adopted".into(),
                1
            ),
            (
                "attempt.transitioned".into(),
                "adopted".into(),
                "started".into(),
                2
            ),
            (
                "run.transitioned".into(),
                "running".into(),
                "succeeded".into(),
                3
            ),
        ]
    );
    assert_eq!(events[1]["attemptId"], "attempt-run-1-1");
    assert_eq!(events[1]["automationId"], "alpha");
    assert_eq!(events[1]["payload"]["attemptNumber"], 1);
    assert_eq!(events[0]["occurrenceId"], "alpha-1");
}

#[test]
fn multi_row_statements_publish_one_event_per_row() {
    let (_temp, conn) = store();
    conn.execute(
        "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
             VALUES
                ('alpha-1', 'alpha', '2026-10-01T09:00:00.000Z', 'planned', 0,
                 '2026-10-01T09:00:00.000Z', '2026-10-01T09:00:00.000Z'),
                ('alpha-2', 'alpha', '2026-10-02T09:00:00.000Z', 'planned', 0,
                 '2026-10-02T09:00:00.000Z', '2026-10-02T09:00:00.000Z'),
                ('alpha-3', 'alpha', '2026-10-03T09:00:00.000Z', 'planned', 0,
                 '2026-10-03T09:00:00.000Z', '2026-10-03T09:00:00.000Z')",
        [],
    )
    .unwrap();
    // One statement, many rows: a batch supersession.
    let changed = conn
        .execute(
            "UPDATE automation_occurrences SET state = 'superseded' WHERE automation_id = 'alpha'",
            [],
        )
        .unwrap();
    assert_eq!(changed, 3);
    for id in ["alpha-1", "alpha-2", "alpha-3"] {
        assert_eq!(
            transitions(&stream(&conn, "occurrence", id)),
            vec![
                (
                    "occurrence.transitioned".into(),
                    "none".into(),
                    "planned".into(),
                    0
                ),
                (
                    "occurrence.transitioned".into(),
                    "planned".into(),
                    "superseded".into(),
                    1
                ),
            ],
            "{id}"
        );
    }
    // A later Rust append still takes a fresh feed position.
    let positions: Vec<i64> = conn
        .prepare("SELECT feed_position FROM automation_events ORDER BY feed_position")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let distinct = positions.iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(distinct.len(), positions.len());
}

#[test]
fn event_ids_are_random_per_event_and_differ_across_stores() {
    let (_one, first) = store();
    let (_two, second) = store();
    insert_occurrence(&first, "alpha-1");
    insert_occurrence(&second, "alpha-1");
    let id = |conn: &Connection| stream(conn, "occurrence", "alpha-1")[0]["eventId"].clone();
    assert_ne!(id(&first), id(&second));
    let stored: String = first
        .query_row(
            "SELECT event_id FROM automation_events WHERE stream_kind = 'occurrence'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(json!(stored), id(&first));
    assert!(stored.starts_with("evt") && stored.len() == 35, "{stored}");
    let scratch: i64 = first
        .query_row(
            "SELECT COUNT(*) FROM automation_event_id_scratch",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scratch, 0);
}

#[test]
fn an_event_write_failure_aborts_the_state_change() {
    let (_temp, conn) = store();
    insert_occurrence(&conn, "alpha-1");
    conn.execute_batch(
        "CREATE TRIGGER refuse_event_writes BEFORE INSERT ON automation_events
             BEGIN SELECT RAISE(ABORT, 'event store unavailable'); END;",
    )
    .unwrap();
    let error = conn
        .execute(
            "UPDATE automation_occurrences SET state = 'claimed' WHERE id = 'alpha-1'",
            [],
        )
        .unwrap_err();
    assert!(
        error.to_string().contains("event store unavailable"),
        "{error}"
    );
    conn.execute_batch("DROP TRIGGER refuse_event_writes")
        .unwrap();
    let state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'alpha-1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "planned");
    assert_eq!(
        transitions(&stream(&conn, "occurrence", "alpha-1")).len(),
        1
    );
    assert_eq!(
        coven_cli::internal::contract::events::stream_head(&conn, "occurrence", "alpha-1").unwrap(),
        Some(0)
    );
}

#[test]
fn a_rolled_back_state_change_publishes_nothing() {
    let (_temp, conn) = store();
    insert_occurrence(&conn, "alpha-1");
    let transaction = conn.unchecked_transaction().unwrap();
    set_state(&transaction, "alpha-1", "claimed");
    transaction.rollback().unwrap();
    assert_eq!(
        transitions(&stream(&conn, "occurrence", "alpha-1")).len(),
        1
    );
    assert_eq!(
        coven_cli::internal::contract::events::stream_head(&conn, "occurrence", "alpha-1").unwrap(),
        Some(0)
    );
}

#[test]
fn nullable_and_nonconforming_ids_are_omitted_not_published_invalid() {
    let (_temp, conn) = store();
    conn.execute(
            "INSERT INTO automation_runs (id, automation_id, runtime, status, started_at)
             VALUES ('run-legacy', 'legacy:odd id', 'coven-code', 'running', '2026-10-01T09:00:00.000Z')",
            [],
        )
        .unwrap();
    let events = stream(&conn, "run", "run-legacy");
    assert_eq!(events.len(), 1);
    assert!(events[0].get("occurrenceId").is_none(), "{}", events[0]);
    assert!(events[0].get("automationId").is_none(), "{}", events[0]);
    assert_eq!(events[0]["runId"], "run-legacy");
    assert_eq!(
        events[0]["payload"]["reason"],
        "Coven recorded the run state"
    );
}
