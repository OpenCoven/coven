use std::collections::BTreeSet;

use chrono::{DateTime, Duration, Utc};
use rusqlite::Connection;
use serde_json::{json, Value};

use super::*;
use crate::automations::definition::RoutineDefinition;
use crate::automations::occurrences::{
    plan_latest_due_occurrence, scheduled_occurrence_id, PlanOutcome,
};
use crate::automations::store::insert_definition_at;

fn at(text: &str) -> DateTime<Utc> {
    crate::timestamp::parse_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

fn definition(id: &str, status: &str, rrule: &str, timezone: &str) -> RoutineDefinition {
    RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": id,
        "name": id,
        "status": status,
        "rrule": rrule,
        "timezone": timezone,
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "cwd": "/work/project",
        "prompt": "PRIVATE-PROMPT"
    }))
    .unwrap()
}

fn store() -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    let conn = crate::store::open_store_from_initialized_template(&path).unwrap();
    (temp, conn)
}

fn request(id: Option<&str>, from: &str, to: &str, observed_at: &str) -> PreviewRequest {
    PreviewRequest {
        id: id.map(str::to_owned),
        from: at(from),
        to: at(to),
        observed_at: at(observed_at),
        limit: MAX_LIMIT,
    }
}

fn found(conn: &Connection, request: &PreviewRequest, now: DateTime<Utc>) -> Preview {
    match preview(conn, request, now).unwrap() {
        Lookup::Found(preview) => preview,
        Lookup::NotFound => panic!("not found"),
        Lookup::Tombstoned => panic!("tombstoned"),
    }
}

fn slots_with(preview: &Preview, disposition: Disposition) -> BTreeSet<String> {
    preview
        .rows
        .iter()
        .filter(|row| row.disposition == disposition)
        .map(|row| row.slot.clone().expect("a slot row"))
        .collect()
}

/// Scheduled occurrences the store holds inside `[from, to)`.
fn planned_in(
    conn: &Connection,
    id: &str,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> BTreeSet<String> {
    let mut statement = conn
        .prepare(
            "SELECT scheduled_for FROM automation_occurrences
             WHERE automation_id = ?1 AND kind = 'scheduled'",
        )
        .unwrap();
    statement
        .query_map([id], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|slot| at(&slot.unwrap()))
        .filter(|slot| *slot >= from && *slot < to)
        .map(|slot| slot.millis_z())
        .collect()
}

/// The schedules the equality tests cover: a daily and a weekly rule, and
/// New York windows across the spring-forward gap (02:00 does not exist on
/// 2027-03-14) and the fall-back repeat (01:00 happens twice on 2026-11-01).
const CASES: &[(&str, &str, &str, &str)] = &[
    (
        "FREQ=DAILY;BYHOUR=9,17",
        "utc",
        "2027-01-04T00:00:00Z",
        "2027-01-11T00:00:00Z",
    ),
    (
        "FREQ=WEEKLY;BYDAY=MO,TH;BYHOUR=6",
        "utc",
        "2027-01-01T00:00:00Z",
        "2027-01-15T00:00:00Z",
    ),
    (
        "FREQ=DAILY;BYHOUR=2",
        "America/New_York",
        "2027-03-10T00:00:00Z",
        "2027-03-20T00:00:00Z",
    ),
    (
        "FREQ=WEEKLY;BYDAY=SA,SU;BYHOUR=2",
        "America/New_York",
        "2027-03-06T00:00:00Z",
        "2027-03-20T00:00:00Z",
    ),
    (
        "FREQ=DAILY;BYHOUR=1",
        "America/New_York",
        "2026-10-28T00:00:00Z",
        "2026-11-07T00:00:00Z",
    ),
    (
        "FREQ=WEEKLY;BYDAY=SU;BYHOUR=1",
        "America/New_York",
        "2026-10-24T00:00:00Z",
        "2026-11-07T00:00:00Z",
    ),
];

fn seeded(
    rrule: &str,
    timezone: &str,
    from: DateTime<Utc>,
) -> (
    tempfile::TempDir,
    Connection,
    RoutineDefinition,
    DateTime<Utc>,
) {
    let (temp, conn) = store();
    let definition = definition("routine", "ACTIVE", rrule, timezone);
    let created = from - Duration::days(1);
    insert_definition_at(&conn, &definition, &created.millis_z()).unwrap();
    (temp, conn, definition, created)
}

#[test]
fn submillisecond_window_never_includes_a_slot_before_its_start() {
    let from = "2027-01-04T09:00:00.000500Z";
    let to = "2027-01-04T17:00:00.000000001Z";
    let observed = "2027-01-04T08:00:00.123456789Z";
    let (_temp, conn, _, created) = seeded("FREQ=DAILY;BYHOUR=9,17", "utc", at(from));
    let preview = found(&conn, &request(None, from, to, observed), created);
    assert_eq!(preview.rows.len(), 1);
    assert_eq!(
        preview.rows[0].slot.as_deref(),
        Some("2027-01-04T17:00:00.000Z")
    );
    assert_eq!(at(&preview.from), at(from));
    assert_eq!(at(&preview.to), at(to));
    assert_eq!(at(&preview.observed_at), at(observed));
}

#[test]
fn slot_advance_preview_equals_the_occurrences_planning_creates_pass_by_pass() {
    for (rrule, timezone, from, to) in CASES {
        let (from, to) = (at(from), at(to));
        let (_temp, conn, definition, created) = seeded(rrule, timezone, from);
        let preview = found(
            &conn,
            &request(
                None,
                &from.rfc3339_offset(),
                &to.rfc3339_offset(),
                &from.rfc3339_offset(),
            ),
            from,
        );
        let would_plan = slots_with(&preview, Disposition::WouldPlan);
        assert!(!would_plan.is_empty(), "{rrule} {timezone}");
        assert_eq!(
            would_plan.len(),
            preview.rows.len(),
            "{rrule} {timezone}: {preview:?}"
        );

        // Advance the clock through the window with a pass every half hour.
        let mut clock = from;
        while clock < to {
            plan_latest_due_occurrence(&conn, &definition, created, clock).unwrap();
            clock += Duration::minutes(30);
        }
        assert_eq!(
            planned_in(&conn, "routine", from, to),
            would_plan,
            "{rrule} {timezone}"
        );
    }
}

#[test]
fn late_pass_preview_equals_the_one_occurrence_a_single_pass_creates() {
    for (rrule, timezone, from, to) in CASES {
        let (from, to) = (at(from), at(to));
        let (_temp, conn, definition, created) = seeded(rrule, timezone, from);
        // The daemon's clock is at `from`; the next pass happens at `to`.
        let preview = found(
            &conn,
            &request(
                None,
                &from.rfc3339_offset(),
                &to.rfc3339_offset(),
                &to.rfc3339_offset(),
            ),
            from,
        );
        let would_plan = slots_with(&preview, Disposition::WouldPlan);
        let collapsed = slots_with(&preview, Disposition::MisfireLatestOnly);
        assert_eq!(would_plan.len(), 1, "{rrule} {timezone}: {preview:?}");
        assert!(!collapsed.is_empty(), "{rrule} {timezone}");

        let outcome = plan_latest_due_occurrence(&conn, &definition, created, to).unwrap();
        assert!(matches!(outcome, PlanOutcome::Planned(_)), "{outcome:?}");
        assert_eq!(
            planned_in(&conn, "routine", from, to),
            would_plan,
            "{rrule} {timezone}"
        );
        // Every collapsed slot is earlier than the one that is planned.
        assert!(collapsed
            .iter()
            .all(|slot| slot < would_plan.first().unwrap()));
    }
}

#[test]
fn local_slots_follow_the_routines_clock_across_both_transitions() {
    let (_temp, conn, ..) = seeded(
        "FREQ=DAILY;BYHOUR=2",
        "America/New_York",
        at("2027-03-12T00:00:00Z"),
    );
    let preview = found(
        &conn,
        &request(
            None,
            "2027-03-12T00:00:00Z",
            "2027-03-17T00:00:00Z",
            "2027-03-12T00:00:00Z",
        ),
        at("2027-03-12T00:00:00Z"),
    );
    let local: Vec<_> = preview
        .rows
        .iter()
        .map(|row| row.local_slot.clone().unwrap())
        .collect();
    // 02:00 does not exist on 2027-03-14, so that day has no slot.
    assert_eq!(
        local,
        [
            "2027-03-12T02:00:00-05:00",
            "2027-03-13T02:00:00-05:00",
            "2027-03-15T02:00:00-04:00",
            "2027-03-16T02:00:00-04:00",
        ]
    );

    let (_temp, conn, ..) = seeded(
        "FREQ=DAILY;BYHOUR=1",
        "America/New_York",
        at("2026-10-31T00:00:00Z"),
    );
    let preview = found(
        &conn,
        &request(
            None,
            "2026-10-31T00:00:00Z",
            "2026-11-03T00:00:00Z",
            "2026-10-31T00:00:00Z",
        ),
        at("2026-10-31T00:00:00Z"),
    );
    let rows: Vec<_> = preview
        .rows
        .iter()
        .map(|row| (row.slot.clone().unwrap(), row.local_slot.clone().unwrap()))
        .collect();
    // 01:00 repeats on 2026-11-01; planning takes the first pass only.
    assert_eq!(
        rows,
        [
            (
                "2026-10-31T05:00:00.000Z".to_owned(),
                "2026-10-31T01:00:00-04:00".to_owned()
            ),
            (
                "2026-11-01T05:00:00.000Z".to_owned(),
                "2026-11-01T01:00:00-04:00".to_owned()
            ),
            (
                "2026-11-02T06:00:00.000Z".to_owned(),
                "2026-11-02T01:00:00-05:00".to_owned()
            ),
        ]
    );
}

#[test]
fn fenced_slots_are_already_planned_and_name_their_occurrence_and_revision() {
    let from = at("2027-01-04T00:00:00Z");
    let (_temp, conn, routine, created) = seeded("FREQ=DAILY;BYHOUR=9", "utc", from);
    let first = at("2027-01-04T09:00:00Z");
    plan_latest_due_occurrence(&conn, &routine, created, first).unwrap();

    let window = request(
        Some("routine"),
        "2027-01-04T00:00:00Z",
        "2027-01-06T00:00:00Z",
        "2027-01-04T10:00:00Z",
    );
    let preview = found(&conn, &window, at("2027-01-04T10:00:00Z"));
    assert_eq!(
        preview.rows,
        [
            Row {
                automation_id: "routine".into(),
                revision: 1,
                slot: Some("2027-01-04T09:00:00.000Z".into()),
                local_slot: Some("2027-01-04T09:00:00+00:00".into()),
                disposition: Disposition::AlreadyPlanned,
                occurrence_id: Some(scheduled_occurrence_id("routine", first)),
                occurrence_revision: Some(1),
            },
            Row {
                automation_id: "routine".into(),
                revision: 1,
                slot: Some("2027-01-05T09:00:00.000Z".into()),
                local_slot: Some("2027-01-05T09:00:00+00:00".into()),
                disposition: Disposition::WouldPlan,
                occurrence_id: None,
                occurrence_revision: None,
            },
        ]
    );

    // A new revision keeps the fence the earlier revision planned: planning
    // would find its id taken and create nothing for that slot.
    let revised = definition("routine", "ACTIVE", "FREQ=DAILY;BYHOUR=9,10", "utc");
    crate::automations::store::update_definition(&conn, &revised)
        .unwrap()
        .unwrap();
    conn.execute(
        "UPDATE automation_definitions SET updated_at = ?1 WHERE id = 'routine'",
        ["2027-01-03T00:00:00.000Z"],
    )
    .unwrap();
    let preview = found(&conn, &window, at("2027-01-04T10:00:00Z"));
    let first_row = &preview.rows[0];
    assert_eq!(first_row.revision, 2);
    assert_eq!(first_row.disposition, Disposition::AlreadyPlanned);
    assert_eq!(first_row.occurrence_revision, Some(1));
    assert_eq!(
        plan_latest_due_occurrence(&conn, &revised, created, first).unwrap(),
        PlanOutcome::AlreadyFenced
    );
}

#[test]
fn slots_at_or_before_the_cursor_are_not_listed() {
    // Created after the window's first slot: planning never considers it.
    let (_temp, conn) = store();
    let routine = definition("routine", "ACTIVE", "FREQ=DAILY;BYHOUR=9", "utc");
    insert_definition_at(&conn, &routine, "2027-01-04T12:00:00.000Z").unwrap();
    let preview = found(
        &conn,
        &request(
            None,
            "2027-01-04T00:00:00Z",
            "2027-01-06T00:00:00Z",
            "2027-01-04T12:00:00Z",
        ),
        at("2027-01-04T12:00:00Z"),
    );
    assert_eq!(
        preview
            .rows
            .iter()
            .map(|row| row.slot.clone().unwrap())
            .collect::<Vec<_>>(),
        ["2027-01-05T09:00:00.000Z"]
    );
}

/// One routine per shape the planner skips, with the single row it gets.
#[test]
fn routines_the_planner_skips_get_one_row_and_never_would_plan() {
    let (_temp, conn) = store();
    for (id, status) in [
        ("active", "ACTIVE"),
        ("paused", "PAUSED"),
        ("disabled", "DISABLED"),
        ("draft", "PAUSED"),
        ("divergent", "PAUSED"),
        ("quarantined", "ACTIVE"),
        ("unreadable", "ACTIVE"),
        ("stale-digest", "ACTIVE"),
        ("unreadable-created", "ACTIVE"),
        ("unreadable-history", "ACTIVE"),
    ] {
        insert_definition_at(
            &conn,
            &definition(id, status, "FREQ=DAILY;BYHOUR=9", "utc"),
            "2027-01-01T00:00:00.000Z",
        )
        .unwrap();
    }
    conn.execute_batch(
        "UPDATE automation_definitions SET status = 'DRAFT', lifecycle_state = 'draft'
             WHERE id = 'draft';
         UPDATE automation_definitions SET status = 'ACTIVE', lifecycle_state = 'active'
             WHERE id = 'divergent';
         UPDATE automation_definitions SET definition_json = '{\"PRIVATE\":1}'
             WHERE id = 'unreadable';
         UPDATE automation_definitions SET definition_digest = printf('%064d', 0)
             WHERE id = 'stale-digest';
         UPDATE automation_definitions SET created_at = 'PRIVATE' WHERE id = 'unreadable-created';
         INSERT INTO automation_occurrences
             (id, automation_id, automation_revision, definition_digest, scheduled_for, kind,
              state, attempt, created_at, updated_at)
         SELECT id || '-history', id, revision, definition_digest, 'PRIVATE', 'scheduled',
                'skipped', 1, '2027-01-01T00:00:00.000Z', '2027-01-01T00:00:00.000Z'
         FROM automation_definitions WHERE id = 'unreadable-history';",
    )
    .unwrap();
    crate::automations::runs::record_retry_exhaustion(
        &conn,
        "quarantined",
        "launch_refused",
        "PRIVATE-REASON",
        at("2027-01-02T00:00:00Z"),
    )
    .unwrap();

    let now = at("2027-01-04T00:00:00Z");
    let preview = found(
        &conn,
        &request(
            None,
            "2027-01-04T00:00:00Z",
            "2027-01-06T00:00:00Z",
            "2027-01-04T00:00:00Z",
        ),
        now,
    );
    let mut skipped: Vec<(String, Disposition)> = preview
        .rows
        .iter()
        .filter(|row| row.automation_id != "active")
        .map(|row| {
            assert_eq!(row.slot, None, "{row:?}");
            (row.automation_id.clone(), row.disposition)
        })
        .collect();
    skipped.sort_by(|left, right| left.0.cmp(&right.0));
    use Disposition::*;
    assert_eq!(
        skipped,
        [
            ("disabled".to_owned(), SkippedNotActive),
            ("divergent".to_owned(), SkippedNotActive),
            ("draft".to_owned(), SkippedNotActive),
            ("paused".to_owned(), SkippedNotActive),
            ("quarantined".to_owned(), SkippedQuarantined),
            ("stale-digest".to_owned(), SkippedDefinitionUnavailable),
            ("unreadable".to_owned(), SkippedDefinitionUnavailable),
            (
                "unreadable-created".to_owned(),
                SkippedDefinitionUnavailable
            ),
            (
                "unreadable-history".to_owned(),
                SkippedDefinitionUnavailable
            ),
        ]
    );
    assert_eq!(slots_with(&preview, WouldPlan).len(), 2);
    assert!(preview
        .rows
        .iter()
        .filter(|row| row.disposition == WouldPlan)
        .all(|row| row.automation_id == "active"));

    // The same row when the routine is asked for by id.
    let one = found(
        &conn,
        &request(
            Some("paused"),
            "2027-01-04T00:00:00Z",
            "2027-01-06T00:00:00Z",
            "2027-01-04T00:00:00Z",
        ),
        now,
    );
    assert_eq!(one.rows.len(), 1);
    assert_eq!(one.rows[0].disposition, SkippedNotActive);
}

#[test]
fn unknown_and_tombstoned_routines_are_told_apart() {
    let (_temp, conn) = store();
    insert_definition_at(
        &conn,
        &definition("gone", "ACTIVE", "FREQ=DAILY;BYHOUR=9", "utc"),
        "2027-01-01T00:00:00.000Z",
    )
    .unwrap();
    conn.execute(
        "UPDATE automation_definitions SET tombstoned_at = '2027-01-02T00:00:00.000Z' WHERE id = 'gone'",
        [],
    )
    .unwrap();
    let now = at("2027-01-04T00:00:00Z");
    let ask = |id| {
        preview(
            &conn,
            &request(
                Some(id),
                "2027-01-04T00:00:00Z",
                "2027-01-05T00:00:00Z",
                "2027-01-04T00:00:00Z",
            ),
            now,
        )
        .unwrap()
    };
    assert!(matches!(ask("missing"), Lookup::NotFound));
    assert!(matches!(ask("gone"), Lookup::Tombstoned));
    // Tombstoned routines are left out of the every-routine preview.
    let all = found(
        &conn,
        &request(
            None,
            "2027-01-04T00:00:00Z",
            "2027-01-05T00:00:00Z",
            "2027-01-04T00:00:00Z",
        ),
        now,
    );
    assert!(all.rows.is_empty());
}

#[test]
fn rows_stop_at_the_limit_and_say_so() {
    let (_temp, conn) = store();
    for id in ["a", "b", "c"] {
        insert_definition_at(
            &conn,
            &definition(id, "ACTIVE", "FREQ=DAILY;BYHOUR=9", "utc"),
            "2027-01-01T00:00:00.000Z",
        )
        .unwrap();
    }
    let now = at("2027-01-04T00:00:00Z");
    let mut window = request(
        None,
        "2027-01-04T00:00:00Z",
        "2027-01-06T00:00:00Z",
        "2027-01-04T00:00:00Z",
    );
    window.limit = 3;
    let preview = found(&conn, &window, now);
    assert!(preview.truncated);
    assert_eq!(
        preview
            .rows
            .iter()
            .map(|row| (row.automation_id.as_str(), row.slot.as_deref().unwrap()))
            .collect::<Vec<_>>(),
        [
            ("a", "2027-01-04T09:00:00.000Z"),
            ("a", "2027-01-05T09:00:00.000Z"),
            ("b", "2027-01-04T09:00:00.000Z"),
        ]
    );
    window.limit = 6;
    let preview = found(&conn, &window, now);
    assert!(!preview.truncated);
    assert_eq!(preview.rows.len(), 6);
}

/// Every table, row by row, so any write shows up.
fn dump(conn: &Connection) -> Vec<(String, Vec<String>)> {
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    tables
        .into_iter()
        .map(|table| {
            let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
            let columns = statement.column_count();
            let mut rows: Vec<String> = statement
                .query_map([], |row| {
                    Ok((0..columns)
                        .map(|index| format!("{:?}", row.get_ref(index).unwrap()))
                        .collect::<Vec<_>>()
                        .join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort();
            (table, rows)
        })
        .collect()
}

#[test]
fn the_preview_writes_nothing() {
    let from = at("2027-01-04T00:00:00Z");
    let (_temp, conn, definition, created) = seeded("FREQ=DAILY;BYHOUR=9,17", "utc", from);
    plan_latest_due_occurrence(&conn, &definition, created, at("2027-01-04T09:00:00Z")).unwrap();
    let before = dump(&conn);
    let changes = conn.total_changes();
    for observed_at in ["2027-01-04T10:00:00Z", "2027-01-08T00:00:00Z"] {
        for id in [None, Some("routine")] {
            found(
                &conn,
                &request(
                    id,
                    "2027-01-04T00:00:00Z",
                    "2027-01-09T00:00:00Z",
                    observed_at,
                ),
                at("2027-01-04T10:00:00Z"),
            );
        }
    }
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(dump(&conn), before);
}

#[test]
fn the_answer_carries_only_ids_times_revisions_and_codes() {
    let from = at("2027-01-04T00:00:00Z");
    let (_temp, conn, definition, created) = seeded("FREQ=DAILY;BYHOUR=9", "utc", from);
    plan_latest_due_occurrence(&conn, &definition, created, at("2027-01-04T09:00:00Z")).unwrap();
    let digest: String = conn
        .query_row(
            "SELECT definition_digest FROM automation_definitions WHERE id = 'routine'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let preview = found(
        &conn,
        &request(
            None,
            "2027-01-04T00:00:00Z",
            "2027-01-09T00:00:00Z",
            "2027-01-07T00:00:00Z",
        ),
        at("2027-01-04T10:00:00Z"),
    );
    let value = serde_json::to_value(&preview).unwrap();
    let text = value.to_string();
    assert!(!text.contains("PRIVATE"), "{text}");
    assert!(!text.contains(&digest), "{text}");
    let allowed_row_fields: BTreeSet<&str> = [
        "automationId",
        "revision",
        "slot",
        "localSlot",
        "disposition",
        "occurrenceId",
        "occurrenceRevision",
    ]
    .into();
    let dispositions: BTreeSet<&str> =
        ["would_plan", "already_planned", "misfire_latest_only"].into();
    for row in value["rows"].as_array().unwrap() {
        for key in row.as_object().unwrap().keys() {
            assert!(allowed_row_fields.contains(key.as_str()), "{key}");
        }
        assert!(
            dispositions.contains(row["disposition"].as_str().unwrap()),
            "{row}"
        );
    }
    let keys: BTreeSet<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        ["from", "observedAt", "rows", "to", "truncated"].into()
    );
}

#[test]
fn requests_are_validated_against_the_daemons_clock() {
    let now = at("2027-01-04T00:00:00Z");
    let base = json!({
        "action": ACTION,
        "from": "2027-01-04T00:00:00Z",
        "to": "2027-01-11T00:00:00Z",
    });
    let parsed = parse_request(&base, now).unwrap();
    assert_eq!(parsed.observed_at, now);
    assert_eq!(parsed.limit, DEFAULT_LIMIT);
    assert_eq!(parsed.id, None);

    let with = |field: &str, value: Value| {
        let mut payload = base.clone();
        if value.is_null() {
            payload.as_object_mut().unwrap().remove(field);
        } else {
            payload[field] = value;
        }
        parse_request(&payload, now)
    };
    let full = with("observedAt", json!("2027-01-05T00:00:00Z")).unwrap();
    assert_eq!(full.observed_at, at("2027-01-05T00:00:00Z"));
    assert_eq!(with("limit", json!(MAX_LIMIT)).unwrap().limit, MAX_LIMIT);
    assert_eq!(
        with("to", json!("2027-01-19T00:00:00Z")).unwrap().to,
        at("2027-01-19T00:00:00Z")
    );
    assert!(with("origin", json!("cli")).is_ok());

    for (field, value, reason) in [
        ("from", Value::Null, "requires `from` and `to`"),
        ("to", Value::Null, "requires `from` and `to`"),
        ("extra", json!(1), "accepts only"),
        ("from", json!("yesterday"), "`from` must be an RFC 3339"),
        ("to", json!(7), "requires `from` and `to`"),
        (
            "to",
            json!("2027-01-04T00:00:00Z"),
            "`to` must be after `from`",
        ),
        (
            "to",
            json!("2027-01-03T00:00:00Z"),
            "`to` must be after `from`",
        ),
        ("to", json!("2027-01-19T00:00:00.001Z"), "at most 15 days"),
        (
            "observedAt",
            json!("2027-01-03T23:59:59Z"),
            "`observedAt` may not be earlier",
        ),
        (
            "observedAt",
            json!("soon"),
            "`observedAt` must be an RFC 3339",
        ),
        ("limit", json!(0), "`limit` must be between 1 and 500"),
        ("limit", json!(501), "`limit` must be between 1 and 500"),
        ("limit", json!(-1), "requires `from` and `to`"),
        ("id", json!(""), "`id` is not a valid automation id"),
        ("id", json!(" padded"), "`id` is not a valid automation id"),
        (
            "id",
            json!("bell\u{7}"),
            "`id` is not a valid automation id",
        ),
    ] {
        let error = with(field, value.clone()).unwrap_err();
        assert!(error.contains(reason), "{field}={value}: {error}");
        // Reasons are fixed text: an input value never comes back.
        if let Some(text) = value.as_str().filter(|text| text.len() > 2) {
            assert!(!error.contains(text), "{error}");
        }
    }
}

#[test]
fn the_control_action_answers_with_the_preview_and_typed_refusals() {
    let (_temp, conn) = store();
    insert_definition_at(
        &conn,
        &definition("routine", "ACTIVE", "FREQ=DAILY;BYHOUR=9", "utc"),
        "2026-01-01T00:00:00.000Z",
    )
    .unwrap();
    let route = |payload: Value| {
        let (status, response) =
            crate::control_plane::route_action(payload, &conn, &crate::api::NoopSessionRuntime);
        (status, serde_json::to_value(response).unwrap())
    };
    let now = Utc::now();
    let (status, response) = route(json!({
        "action": ACTION,
        "from": now.rfc3339_offset(),
        "to": (now + Duration::days(3)).rfc3339_offset(),
        "id": "routine",
    }));
    assert_eq!(status, 200, "{response}");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["event"]["action"], ACTION);
    let rows = response["event"]["payload"]["preview"]["rows"]
        .as_array()
        .unwrap();
    assert!((2..=3).contains(&rows.len()), "{response}");
    assert!(
        rows.iter().all(|row| row["disposition"] == "would_plan"),
        "{response}"
    );

    let (status, response) = route(json!({"action": ACTION, "from": "x", "to": "y"}));
    assert_eq!(status, 400, "{response}");
    assert_eq!(response["error"]["code"], "VALIDATION_FAILED");

    let window = json!({
        "action": ACTION,
        "from": now.rfc3339_offset(),
        "to": (now + Duration::days(1)).rfc3339_offset(),
        "id": "missing",
    });
    let (status, response) = route(window);
    assert_eq!(status, 404, "{response}");
    assert_eq!(response["error"]["code"], "NOT_FOUND");
}
