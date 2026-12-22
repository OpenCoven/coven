use coven_cli::internal::automations_store::{insert_definition, update_definition};
use coven_cli::internal::definition::RoutineDefinition;
use coven_cli::internal::occurrences::*;
use coven_cli::timestamp::{Rfc3339, UtcTime};
use rusqlite::{params, Connection};
use serde_json::json;

fn temp_store() -> (tempfile::TempDir, Connection) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    let conn = coven_cli::internal::open_store(&path).unwrap();
    (temp, conn)
}

#[test]
fn scheduler_takeover_reclaims_unlaunched_work_with_a_new_generation() {
    let (temp, conn) = temp_store();
    let routine = definition("leader-takeover", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 9, 1, 9, 30, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(now - jiff::SignedDuration::from_hours(24)), routine.id],
    )
    .unwrap();

    let first = coven_cli::internal::acquire_scheduler_leadership(temp.path(), &conn, now).unwrap();
    let first_tick = tick_with_scheduler_fence(
        &conn,
        now,
        &coven_cli::internal::scheduler_leadership_fence(&first),
    )
    .unwrap();
    let occurrence_id = first_tick
        .claimed
        .first()
        .expect("first leader should claim the due occurrence")
        .clone();
    drop(first);

    let second = coven_cli::internal::acquire_scheduler_leadership(
        temp.path(),
        &conn,
        now + jiff::SignedDuration::from_secs(1),
    )
    .unwrap();
    let second_tick = tick_with_scheduler_fence(
        &conn,
        now + jiff::SignedDuration::from_secs(1),
        &coven_cli::internal::scheduler_leadership_fence(&second),
    )
    .unwrap();

    assert_eq!(second_tick.recovered, 1);
    assert_eq!(second_tick.claimed, vec![occurrence_id.clone()]);
    let (generation, attempt): (i64, i64) = conn
        .query_row(
            "SELECT scheduler_generation, attempt
             FROM automation_occurrences
             WHERE id = ?1",
            [&occurrence_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        generation,
        coven_cli::internal::scheduler_leadership_fence(&second).generation()
    );
    assert_eq!(attempt, 2);
}

#[test]
fn stale_scheduler_generation_cannot_tick_after_takeover() {
    let (temp, conn) = temp_store();
    let now = UtcTime::from_ymd_hms(2026, 9, 1, 9, 30, 0).unwrap();
    let first = coven_cli::internal::acquire_scheduler_leadership(temp.path(), &conn, now).unwrap();
    let stale_fence = coven_cli::internal::scheduler_leadership_fence(&first);
    drop(first);
    let _second = coven_cli::internal::acquire_scheduler_leadership(
        temp.path(),
        &conn,
        now + jiff::SignedDuration::from_secs(1),
    )
    .unwrap();

    let error = tick_with_scheduler_fence(
        &conn,
        now + jiff::SignedDuration::from_secs(1),
        &stale_fence,
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("scheduler fence is stale"),
        "{error:#}"
    );
}

#[test]
fn stale_scheduler_fence_cannot_claim_without_the_tick_guard() {
    let (temp, conn) = temp_store();
    let routine = definition("stale-direct-claim", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 9, 1, 9, 30, 0).unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest,
             scheduled_for, kind, state, attempt, created_at, updated_at)
         SELECT 'stale-direct-claim-occurrence', id, revision, definition_digest,
                ?1, 'scheduled', 'planned', 0, ?1, ?1
         FROM automation_definitions
         WHERE id = ?2",
        rusqlite::params![iso(now), routine.id],
    )
    .unwrap();
    let first = coven_cli::internal::acquire_scheduler_leadership(temp.path(), &conn, now).unwrap();
    let stale_fence = coven_cli::internal::scheduler_leadership_fence(&first);
    drop(first);
    let _second = coven_cli::internal::acquire_scheduler_leadership(
        temp.path(),
        &conn,
        now + jiff::SignedDuration::from_secs(1),
    )
    .unwrap();

    let error = claim_due_occurrence_with_scheduler_fence(
        &conn,
        &routine.id,
        "daemon",
        60,
        now + jiff::SignedDuration::from_secs(1),
        &stale_fence,
    )
    .unwrap_err();

    assert!(error.contains("scheduler fence is stale"), "{error}");
    let state: String = conn
        .query_row(
            "SELECT state
             FROM automation_occurrences
             WHERE id = 'stale-direct-claim-occurrence'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "planned");
}

#[test]
fn stale_scheduler_fence_cannot_recover_a_successor_claim() {
    let (temp, conn) = temp_store();
    let routine = definition("successor-claim", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 9, 1, 9, 30, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(now - jiff::SignedDuration::from_hours(24)), routine.id],
    )
    .unwrap();
    let first = coven_cli::internal::acquire_scheduler_leadership(temp.path(), &conn, now).unwrap();
    let stale_fence = coven_cli::internal::scheduler_leadership_fence(&first);
    drop(first);
    let second = coven_cli::internal::acquire_scheduler_leadership(
        temp.path(),
        &conn,
        now + jiff::SignedDuration::from_secs(1),
    )
    .unwrap();
    let report = tick_with_scheduler_fence(
        &conn,
        now + jiff::SignedDuration::from_secs(1),
        &coven_cli::internal::scheduler_leadership_fence(&second),
    )
    .unwrap();
    let occurrence_id = report.claimed.first().unwrap();

    let error = recover_stale_scheduler_claims(
        &conn,
        &stale_fence,
        now + jiff::SignedDuration::from_secs(2),
    )
    .unwrap_err();

    assert!(
        error.to_string().contains("scheduler fence is stale"),
        "{error:#}"
    );
    let (state, generation): (String, i64) = conn
        .query_row(
            "SELECT state, scheduler_generation
             FROM automation_occurrences
             WHERE id = ?1",
            [occurrence_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, "claimed");
    assert_eq!(
        generation,
        coven_cli::internal::scheduler_leadership_fence(&second).generation()
    );
}

#[test]
fn elected_scheduler_recovers_an_expired_manual_claim() {
    let (temp, conn) = temp_store();
    let routine = definition("expired-manual", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 9, 1, 9, 30, 0).unwrap();
    assert!(insert_claimed_occurrence(
        &conn,
        "expired-manual-occurrence",
        &routine.id,
        "manual",
        60,
        now - jiff::SignedDuration::from_mins(61),
    )
    .unwrap());
    let leader =
        coven_cli::internal::acquire_scheduler_leadership(temp.path(), &conn, now).unwrap();

    assert_eq!(
        recover_expired_leases_with_scheduler_fence(
            &conn,
            now,
            &coven_cli::internal::scheduler_leadership_fence(&leader)
        )
        .unwrap(),
        1
    );
    let state: String = conn
        .query_row(
            "SELECT state
             FROM automation_occurrences
             WHERE id = 'expired-manual-occurrence'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "failed");
}

#[test]
fn migration_classifies_existing_manual_occurrences() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE automation_occurrences (
            id TEXT PRIMARY KEY NOT NULL,
            automation_id TEXT NOT NULL,
            scheduled_for TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'planned',
            lease_owner TEXT,
            lease_expires_at TEXT,
            attempt INTEGER NOT NULL DEFAULT 0,
            failure_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(automation_id, scheduled_for)
        );",
    )
    .unwrap();
    let slot = UtcTime::from_ymd_hms(2026, 8, 30, 9, 0, 0).unwrap();
    let scheduled_id = format!("daily-{}", slot.timestamp_millis());
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
         VALUES
            (?1, 'daily', '2026-08-30T09:00:00.000Z', 'succeeded', 1, ?2, ?2),
            ('occ-manual', 'daily', '2026-08-30T09:30:00.000Z', 'failed', 1, ?2, ?2)",
        rusqlite::params![scheduled_id, iso(slot)],
    )
    .unwrap();

    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    ensure_occurrence_kind(&conn).unwrap();
    conn.execute_batch("COMMIT").unwrap();

    let rows: Vec<(String, String, String)> = conn
        .prepare(
            "SELECT id, kind, scheduled_for
             FROM automation_occurrences
             ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(rows[0].1, "scheduled");
    assert_eq!(rows[0].2, "2026-08-30T09:00:00.000Z");
    assert_eq!(rows[1].1, "manual");
    assert_eq!(rows[1].2, "2026-08-30T09:30:00.000000000Z");
    let has_scheduler_generation: bool = conn
        .prepare("PRAGMA table_info(automation_occurrences)")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(1))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .iter()
        .any(|column| column == "scheduler_generation");
    assert!(has_scheduler_generation);
}

#[test]
fn initialize_store_migrates_the_previous_occurrence_schema() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE automation_occurrences (
            id TEXT PRIMARY KEY NOT NULL,
            automation_id TEXT NOT NULL,
            scheduled_for TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'planned',
            lease_owner TEXT,
            lease_expires_at TEXT,
            attempt INTEGER NOT NULL DEFAULT 0,
            failure_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(automation_id, scheduled_for)
        );
        INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
        VALUES
            ('occ-manual', 'daily', '2026-08-30T09:30:00.000Z', 'failed', 1,
             '2026-08-30T09:30:00.000Z', '2026-08-30T09:30:00.000Z');",
    )
    .unwrap();
    drop(conn);

    let conn = coven_cli::internal::open_store(&path).unwrap();
    let migrated: (String, String) = conn
        .query_row(
            "SELECT kind, scheduled_for
             FROM automation_occurrences
             WHERE id = 'occ-manual'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(migrated.0, "manual");
    assert_eq!(migrated.1, "2026-08-30T09:30:00.000000000Z");
}

fn definition(id: &str, status: &str, rrule: &str) -> RoutineDefinition {
    RoutineDefinition::from_json(&json!({
        "schemaVersion": 1,
        "id": id,
        "name": id,
        "status": status,
        "rrule": rrule,
        "timezone": "utc",
        "misfire": "latest",
        "overlap": "forbid",
        "timeoutMinutes": 30,
        "runtime": "coven-code",
        "prompt": "Do the thing."
    }))
    .unwrap()
}

/// The definition row is stamped with the real current time by
/// insert_definition, so every test ticks at the real now (or later) to
/// stay past the routine's creation.
fn real_now() -> UtcTime {
    UtcTime::now()
}

#[test]
fn persisted_pacific_alias_keeps_one_fence_per_morning_across_restart() {
    let (temp, conn) = temp_store();
    let mut routine = definition("pacific", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    routine.timezone = serde_json::from_value(json!("Canada/Pacific")).unwrap();
    let stored = coven_cli::internal::automations_store::insert_definition_at(
        &conn,
        &routine,
        "2026-10-31T15:00:00.000Z",
    )
    .unwrap();
    drop(conn);
    for (month, day) in [(10, 31), (11, 1), (11, 2)] {
        let instant = UtcTime::from_ymd_hms(2026, month, day, 16, 0, 0).unwrap();
        let path = temp.path().join("store.sqlite");
        let conn = coven_cli::internal::open_store(&path).unwrap();
        let reloaded = coven_cli::internal::automations_store::get_definition(&conn, "pacific")
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.definition_digest, stored.definition_digest);
        assert_eq!(reloaded.definition_json, stored.definition_json);
        let report = tick_planning(&conn, instant).unwrap();
        assert_eq!(report.planned.len(), 1, "{instant}");
        assert_eq!(
            report.planned[0],
            scheduled_occurrence_id("pacific", instant)
        );
        drop(conn);
        let reopened = coven_cli::internal::open_store(&path).unwrap();
        let retry =
            tick_planning(&reopened, instant + jiff::SignedDuration::from_hours(1)).unwrap();
        assert!(retry.planned.is_empty());
        assert_eq!(retry.already_fenced, 1);
    }
}

#[test]
fn plans_the_latest_missed_daily_slot() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    // Backdate creation one day so at least one 09:00 slot is missed at
    // any tick hour (today's 09:00 when now is past it, yesterday's
    // otherwise).
    let old_created = (real_now() - jiff::SignedDuration::from_hours(24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = 'daily'",
        rusqlite::params![old_created],
    )
    .unwrap();

    let report = tick_planning(&conn, real_now()).unwrap();
    assert_eq!(report.planned.len(), 1);
    assert_eq!(report.already_fenced, 0);

    // A second tick finds the same latest slot, but the unique fence keeps
    // it from being planned twice.
    let second = tick_planning(&conn, real_now()).unwrap();
    assert!(second.planned.is_empty());
    assert_eq!(second.already_fenced, 1);
}

#[test]
fn new_occurrences_pin_the_current_definition_revision_and_digest() {
    let (_temp, conn) = temp_store();
    let initial = definition("pinned", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &initial).unwrap();
    let mut routine = initial;
    routine.prompt = "Revision two.".to_string();
    let revised = update_definition(&conn, &routine).unwrap().unwrap();
    let expected_digest = revised.definition_digest.unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 29, 8, 0, 0).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 8, 30, 10, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions SET updated_at = ?1 WHERE id = ?2",
        rusqlite::params![iso(created_at), routine.id],
    )
    .unwrap();

    let PlanOutcome::Planned(planned) =
        plan_latest_due_occurrence(&conn, &routine, created_at, now).unwrap()
    else {
        panic!("expected a planned occurrence");
    };
    assert!(insert_claimed_occurrence(
        &conn,
        "manual-pinned",
        "pinned",
        "operator",
        60,
        now + jiff::SignedDuration::from_mins(1),
    )
    .unwrap());

    for occurrence_id in [planned.id.as_str(), "manual-pinned"] {
        let pin: (i64, String) = conn
            .query_row(
                "SELECT automation_revision, definition_digest
                 FROM automation_occurrences
                 WHERE id = ?1",
                [occurrence_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(pin, (2, expected_digest.clone()));
    }
}

#[test]
fn planning_refuses_a_definition_that_changed_after_it_was_loaded() {
    let (_temp, conn) = temp_store();
    let stale = definition("planning-race", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &stale).unwrap();
    let paused = definition("planning-race", "PAUSED", "FREQ=DAILY;BYHOUR=10");
    update_definition(&conn, &paused).unwrap().unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 29, 8, 0, 0).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 8, 30, 10, 0, 0).unwrap();

    let error = plan_latest_due_occurrence(&conn, &stale, created_at, now).unwrap_err();

    assert!(error.contains("definition changed while planning"));
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM automation_occurrences WHERE automation_id = 'planning-race'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn planning_accepts_legacy_optional_fields_that_normalize_on_serialize() {
    let (_temp, conn) = temp_store();
    let definition_json = r#"{"schemaVersion":1,"id":"legacy-normalized","name":"Legacy normalized","status":"ACTIVE","rrule":"FREQ=DAILY;BYHOUR=9","timezone":"utc","misfire":"latest","overlap":"forbid","timeoutMinutes":30,"runtime":"coven-code","familiarId":null,"cwd":"/tmp/project","outputTarget":null,"prompt":"Do the thing.","model":null,"tags":[]}"#;
    let digest =
        coven_cli::internal::contract::migration::definition_digest(definition_json).unwrap();
    conn.execute(
        "INSERT INTO automation_definitions (
            id, name, status, definition_json, revision, definition_digest, lifecycle_state,
            tombstoned_at, authority_version, created_at, updated_at
         ) VALUES (
            'legacy-normalized', 'Legacy normalized', 'ACTIVE', ?1, 1, ?2, 'active',
            NULL, 0, '2026-08-29T08:00:00.000Z', '2026-08-29T08:00:00.000Z'
         )",
        rusqlite::params![definition_json, digest],
    )
    .unwrap();
    let definition: RoutineDefinition = serde_json::from_str(definition_json).unwrap();

    let outcome = plan_latest_due_occurrence(
        &conn,
        &definition,
        UtcTime::from_ymd_hms(2026, 8, 29, 8, 0, 0).unwrap(),
        UtcTime::from_ymd_hms(2026, 8, 30, 10, 0, 0).unwrap(),
    )
    .unwrap();

    assert!(matches!(outcome, PlanOutcome::Planned(_)));
}

#[test]
fn collapses_three_missed_days_to_the_latest() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    // Simulate a routine created four days ago.
    let old_created = (real_now() - jiff::SignedDuration::from_hours(4 * 24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = 'daily'",
        rusqlite::params![old_created],
    )
    .unwrap();

    let report = tick_planning(&conn, real_now()).unwrap();
    assert_eq!(
        report.planned.len(),
        1,
        "misfire latest plans exactly one slot"
    );

    let scheduled: String = conn
        .query_row(
            "SELECT scheduled_for FROM automation_occurrences WHERE automation_id = 'daily'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(scheduled.ends_with("T09:00:00.000Z"), "{scheduled}");
    // The fenced slot is within the last day-and-a-half, not a four-day
    // backfill of every missed morning.
    let scheduled_at = coven_cli::timestamp::parse_rfc3339(&scheduled).unwrap();
    assert!(
        scheduled_at > real_now() - jiff::SignedDuration::from_hours(36),
        "{scheduled}"
    );
}

#[test]
fn long_downtime_still_collapses_to_the_latest_slot() {
    let (_temp, conn) = temp_store();
    let routine = definition(
        "hourly-slots",
        "ACTIVE",
        "FREQ=DAILY;BYHOUR=0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23",
    );
    insert_definition(&conn, &routine).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 20, 0, 0, 0).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 8, 30, 23, 30, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(created_at), routine.id],
    )
    .unwrap();
    let outcome = plan_latest_due_occurrence(&conn, &routine, created_at, now).unwrap();
    let PlanOutcome::Planned(occurrence) = outcome else {
        panic!("expected the latest missed occurrence, got {outcome:?}");
    };
    assert_eq!(occurrence.scheduled_for, "2026-08-30T23:00:00.000Z");
}

#[test]
fn clock_forward_collapses_to_latest_and_backward_replan_adds_no_older_fence() {
    let (_temp, conn) = temp_store();
    let routine = definition("clock-jump", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 1, 1, 8, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions SET created_at = ?1, updated_at = ?1 WHERE id = ?2",
        rusqlite::params![iso(created_at), routine.id],
    )
    .unwrap();

    let first_now = UtcTime::from_ymd_hms(2026, 1, 1, 10, 0, 0).unwrap();
    assert!(matches!(
        plan_latest_due_occurrence(&conn, &routine, created_at, first_now).unwrap(),
        PlanOutcome::Planned(_)
    ));

    let forward_now = UtcTime::from_ymd_hms(2026, 1, 5, 12, 0, 0).unwrap();
    let PlanOutcome::Planned(forward) =
        plan_latest_due_occurrence(&conn, &routine, created_at, forward_now).unwrap()
    else {
        panic!("forward jump should plan the latest due slot");
    };
    assert_eq!(forward.scheduled_for, "2026-01-05T09:00:00.000Z");

    let backward_now = UtcTime::from_ymd_hms(2026, 1, 3, 12, 0, 0).unwrap();
    assert_eq!(
        plan_latest_due_occurrence(&conn, &routine, created_at, backward_now).unwrap(),
        PlanOutcome::NotDue
    );

    let slots: Vec<String> = conn
        .prepare(
            "SELECT scheduled_for FROM automation_occurrences
             WHERE automation_id = ?1 ORDER BY scheduled_for",
        )
        .unwrap()
        .query_map([&routine.id], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        slots,
        vec!["2026-01-01T09:00:00.000Z", "2026-01-05T09:00:00.000Z"]
    );
}

#[test]
fn revised_schedule_plans_only_slots_after_the_revision_effective_time() {
    let (_temp, conn) = temp_store();
    let initial = definition("future-only", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &initial).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 30, 8, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(created_at), initial.id],
    )
    .unwrap();
    let first_now = UtcTime::from_ymd_hms(2026, 8, 30, 10, 0, 0).unwrap();
    let PlanOutcome::Planned(first) =
        plan_latest_due_occurrence(&conn, &initial, created_at, first_now).unwrap()
    else {
        panic!("expected the original revision's 09:00 occurrence");
    };
    assert_eq!(first.scheduled_for, "2026-08-30T09:00:00.000Z");

    let revised = definition("future-only", "ACTIVE", "FREQ=DAILY;BYHOUR=11");
    update_definition(&conn, &revised).unwrap().unwrap();
    let revised_at = UtcTime::from_ymd_hms(2026, 8, 30, 12, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions SET updated_at = ?1 WHERE id = ?2",
        rusqlite::params![iso(revised_at), revised.id],
    )
    .unwrap();

    let same_day = UtcTime::from_ymd_hms(2026, 8, 30, 12, 30, 0).unwrap();
    assert_eq!(
        plan_latest_due_occurrence(&conn, &revised, created_at, same_day).unwrap(),
        PlanOutcome::NotDue
    );

    let older_revision_slot = UtcTime::from_ymd_hms(2026, 8, 31, 11, 0, 0).unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences (
            id, automation_id, automation_revision, scheduled_for, kind,
            state, attempt, created_at, updated_at
         ) VALUES (?1, ?2, 1, ?3, 'scheduled', 'succeeded', 1, ?3, ?3)",
        rusqlite::params![
            format!("{}-{}", revised.id, older_revision_slot.timestamp_millis()),
            revised.id,
            iso(older_revision_slot),
        ],
    )
    .unwrap();
    let duplicate_time = UtcTime::from_ymd_hms(2026, 8, 31, 11, 30, 0).unwrap();
    assert_eq!(
        plan_latest_due_occurrence(&conn, &revised, created_at, duplicate_time).unwrap(),
        PlanOutcome::AlreadyFenced
    );

    let next_day = UtcTime::from_ymd_hms(2026, 9, 1, 11, 30, 0).unwrap();
    let PlanOutcome::Planned(next) =
        plan_latest_due_occurrence(&conn, &revised, created_at, next_day).unwrap()
    else {
        panic!("expected the first post-revision 11:00 occurrence");
    };
    assert_eq!(next.scheduled_for, "2026-09-01T11:00:00.000Z");

    let pins: Vec<(String, i64)> = conn
        .prepare(
            "SELECT scheduled_for, automation_revision
             FROM automation_occurrences
             WHERE automation_id = ?1
             ORDER BY scheduled_for",
        )
        .unwrap()
        .query_map([&revised.id], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        pins,
        vec![
            ("2026-08-30T09:00:00.000Z".to_string(), 1),
            ("2026-08-31T11:00:00.000Z".to_string(), 1),
            ("2026-09-01T11:00:00.000Z".to_string(), 2),
        ]
    );
}

#[test]
fn migrated_revision_one_uses_updated_at_as_its_effective_time() {
    let (_temp, conn) = temp_store();
    let routine = definition("migrated-revision-one", "ACTIVE", "FREQ=DAILY;BYHOUR=11");
    insert_definition(&conn, &routine).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 1, 8, 0, 0).unwrap();
    let updated_at = UtcTime::from_ymd_hms(2026, 8, 30, 12, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?2
         WHERE id = ?3",
        rusqlite::params![iso(created_at), iso(updated_at), routine.id],
    )
    .unwrap();

    let now = UtcTime::from_ymd_hms(2026, 8, 30, 12, 30, 0).unwrap();

    assert_eq!(
        plan_latest_due_occurrence(&conn, &routine, created_at, now).unwrap(),
        PlanOutcome::NotDue
    );
}

#[test]
fn unverifiable_reused_id_history_does_not_advance_the_current_revision_cursor() {
    let (_temp, conn) = temp_store();
    let routine = definition("reused-id", "ACTIVE", "FREQ=DAILY;BYHOUR=13");
    let record = insert_definition(&conn, &routine).unwrap();
    let effective_at = UtcTime::from_ymd_hms(2026, 8, 30, 12, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(effective_at), routine.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences (
            id, automation_id, automation_revision, definition_digest,
            scheduled_for, kind, state, attempt, created_at, updated_at
         ) VALUES (
            'old-unverifiable', ?1, 1, NULL,
            '2026-09-05T09:00:00.000Z', 'scheduled', 'succeeded', 1,
            '2026-08-01T09:00:00.000Z', '2026-08-01T09:05:00.000Z'
         )",
        [&routine.id],
    )
    .unwrap();

    let now = UtcTime::from_ymd_hms(2026, 8, 30, 13, 30, 0).unwrap();
    let PlanOutcome::Planned(planned) =
        plan_latest_due_occurrence(&conn, &routine, effective_at, now).unwrap()
    else {
        panic!("unverifiable reused-id history delayed the current definition");
    };

    assert_eq!(planned.scheduled_for, "2026-08-30T13:00:00.000Z");
    let current_pin: (i64, String) = conn
        .query_row(
            "SELECT automation_revision, definition_digest
             FROM automation_occurrences
             WHERE id = ?1",
            [&planned.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        current_pin,
        (
            1,
            record
                .definition_digest
                .expect("inserted definition digest")
        )
    );
}

#[test]
fn latest_misfire_supersedes_an_older_planned_fence() {
    let (_temp, conn) = temp_store();
    let routine = definition(
        "hourly-slots",
        "ACTIVE",
        "FREQ=DAILY;BYHOUR=0,1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23",
    );
    insert_definition(&conn, &routine).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 20, 0, 0, 0).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 8, 30, 23, 30, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(created_at), routine.id],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
         VALUES ('stale', ?1, '2026-08-20T01:00:00.000Z', 'planned', 0, ?2, ?2)",
        rusqlite::params![routine.id, iso(created_at)],
    )
    .unwrap();

    let outcome = plan_latest_due_occurrence(&conn, &routine, created_at, now).unwrap();
    let PlanOutcome::Planned(latest) = outcome else {
        panic!("expected latest occurrence, got {outcome:?}");
    };
    let claimed = claim_due_occurrence(&conn, &routine.id, "daemon", 60, now)
        .unwrap()
        .expect("latest occurrence should be claimable");

    assert_eq!(claimed, latest.id);
    let stale_state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'stale'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_state, "skipped");
    let stale_reason: String = conn
        .query_row(
            "SELECT failure_reason FROM automation_occurrences WHERE id = 'stale'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_reason, "superseded by latest misfire policy");
}

#[test]
fn stored_output_target_definition_is_not_planned() {
    let (_temp, conn) = temp_store();
    let mut routine = definition("legacy-output", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    routine.output_target = Some(coven_cli::internal::definition::OutputTarget::Uncertified(
        serde_json::json!("result.md"),
    ));
    insert_definition(&conn, &routine).unwrap();

    let report = tick_planning(&conn, real_now()).unwrap();

    assert!(report.planned.is_empty());
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].contains("outputTarget is not supported"));
}

#[test]
fn invalid_stored_definition_does_not_block_valid_planning() {
    let (_temp, conn) = temp_store();
    let valid = definition("valid", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    let mut invalid = definition("invalid", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    invalid.output_target = Some(coven_cli::internal::definition::OutputTarget::Uncertified(
        serde_json::json!("result.md"),
    ));
    insert_definition(&conn, &valid).unwrap();
    insert_definition(&conn, &invalid).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 28, 8, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions SET created_at = ?1, updated_at = ?1",
        rusqlite::params![iso(created_at)],
    )
    .unwrap();

    let report =
        tick_planning(&conn, UtcTime::from_ymd_hms(2026, 8, 28, 10, 0, 0).unwrap()).unwrap();

    assert_eq!(report.planned.len(), 1);
    assert!(report.planned[0].starts_with("valid-"));
    assert_eq!(report.failed.len(), 1);
    assert!(report.failed[0].contains("stored routine `invalid` is invalid"));
    assert!(report.failed[0].contains("outputTarget is not supported"));
}

#[test]
fn future_slots_are_not_fenced() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    // A slot strictly later today (wrapping into tomorrow when late in
    // the evening) is in the future for this routine.
    let future_hour = (now.utc_hour() + 2) % 24;
    let rrule = format!("FREQ=DAILY;BYHOUR={future_hour}");
    insert_definition(&conn, &definition("future", "ACTIVE", &rrule)).unwrap();

    let report = tick_planning(&conn, now).unwrap();
    assert!(
        report.planned.is_empty(),
        "future slots must not be fenced: {report:?}"
    );
    assert_eq!(report.already_fenced, 0);
}

#[test]
fn claims_the_earliest_due_occurrence_with_a_lease() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    let old_created = (real_now() - jiff::SignedDuration::from_hours(24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = 'daily'",
        rusqlite::params![old_created],
    )
    .unwrap();
    tick_planning(&conn, real_now()).unwrap();

    let claimed = claim_due_occurrence(&conn, "daily", "daemon-a", 60, real_now()).unwrap();
    assert!(claimed.is_some());

    // A second claimant finds nothing left to claim.
    let second = claim_due_occurrence(&conn, "daily", "daemon-b", 60, real_now()).unwrap();
    assert!(second.is_none());
}

#[test]
fn terminal_manual_occurrences_do_not_supersede_a_scheduled_plan() {
    for manual_state in ["failed", "succeeded"] {
        let (_temp, conn) = temp_store();
        let now = UtcTime::from_ymd_hms(2026, 8, 30, 11, 0, 0).unwrap();
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
             VALUES
                ('scheduled', 'daily', '2026-08-30T09:00:00.000Z', 'planned', 0, ?1, ?1),
                ('manual', 'daily', '2026-08-30T10:00:00.000Z', ?2, 1, ?1, ?1)",
            rusqlite::params![iso(now), manual_state],
        )
        .unwrap();

        assert_eq!(
            claim_due_occurrence(&conn, "daily", "daemon", 60, now).unwrap(),
            Some("scheduled".to_string()),
            "manual state {manual_state} suppressed scheduled work"
        );
    }
}

#[test]
fn claimed_manual_occurrence_does_not_supersede_a_scheduled_plan() {
    let (_temp, conn) = temp_store();
    let now = UtcTime::from_ymd_hms(2026, 8, 30, 11, 0, 0).unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, lease_owner, lease_expires_at,
             attempt, created_at, updated_at)
         VALUES
            ('scheduled', 'daily', '2026-08-30T09:00:00.000Z', 'planned', NULL, NULL, 0, ?1, ?1),
            ('manual', 'daily', '2026-08-30T10:00:00.000Z', 'claimed', 'manual', ?2, 1, ?1, ?1)",
        rusqlite::params![iso(now), iso(now + jiff::SignedDuration::from_mins(60))],
    )
    .unwrap();

    assert_eq!(
        claim_due_occurrence(&conn, "daily", "daemon", 60, now).unwrap(),
        None
    );
    let scheduled_state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'scheduled'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scheduled_state, "planned");
}

#[test]
fn manual_occurrence_does_not_advance_the_schedule_cursor() {
    for manual_state in ["claimed", "failed", "succeeded"] {
        let (_temp, conn) = temp_store();
        let routine = definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
        insert_definition(&conn, &routine).unwrap();
        let created_at = UtcTime::from_ymd_hms(2026, 8, 29, 8, 0, 0).unwrap();
        let now = UtcTime::from_ymd_hms(2026, 8, 30, 9, 59, 0).unwrap();
        conn.execute(
            "UPDATE automation_definitions
             SET created_at = ?1, updated_at = ?1
             WHERE id = ?2",
            rusqlite::params![iso(created_at), routine.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, lease_owner, lease_expires_at,
                 attempt, created_at, updated_at)
             VALUES ('manual', ?1, '2026-08-30T09:30:00.000Z', 'manual', ?2, 'manual', ?3, 1, ?3, ?3)",
            rusqlite::params![
                routine.id,
                manual_state,
                iso(now + jiff::SignedDuration::from_mins(60))
            ],
        )
        .unwrap();

        let outcome = plan_latest_due_occurrence(&conn, &routine, created_at, now).unwrap();

        let PlanOutcome::Planned(occurrence) = outcome else {
            panic!("manual state {manual_state} advanced schedule cursor: {outcome:?}");
        };
        assert_eq!(occurrence.scheduled_for, "2026-08-30T09:00:00.000Z");
    }
}

#[test]
fn manual_run_at_exact_slot_does_not_consume_the_schedule_fence() {
    let (_temp, conn) = temp_store();
    let routine = definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9");
    insert_definition(&conn, &routine).unwrap();
    let created_at = UtcTime::from_ymd_hms(2026, 8, 29, 8, 0, 0).unwrap();
    let slot = UtcTime::from_ymd_hms(2026, 8, 30, 9, 0, 0).unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = ?2",
        rusqlite::params![iso(created_at), routine.id],
    )
    .unwrap();
    assert!(
        insert_claimed_occurrence(&conn, "manual-exact-slot", &routine.id, "manual", 60, slot,)
            .unwrap()
    );
    assert!(settle_occurrence(
        &conn,
        "manual-exact-slot",
        "failed",
        Some("synthetic manual failure"),
        slot + jiff::SignedDuration::from_mins(1),
    )
    .unwrap());

    let outcome = plan_latest_due_occurrence(
        &conn,
        &routine,
        created_at,
        slot + jiff::SignedDuration::from_mins(2),
    )
    .unwrap();

    let PlanOutcome::Planned(occurrence) = outcome else {
        panic!("manual occurrence consumed schedule fence: {outcome:?}");
    };
    assert_eq!(occurrence.scheduled_for, "2026-08-30T09:00:00.000Z");
}

#[test]
fn overlap_forbid_does_not_claim_while_an_occurrence_is_running() {
    let (_temp, conn) = temp_store();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
         VALUES
            ('running', 'daily', '2020-01-01T00:00:00.000Z', 'running', 1,
             '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z'),
            ('next', 'daily', '2020-01-01T00:01:00.000Z', 'planned', 0,
             '2020-01-01T00:01:00.000Z', '2020-01-01T00:01:00.000Z')",
        [],
    )
    .unwrap();

    let claimed = claim_due_occurrence(&conn, "daily", "daemon", 60, real_now()).unwrap();
    assert!(claimed.is_none());
    let next_state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'next'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(next_state, "planned");
}

#[test]
fn recovers_expired_leases_to_failed() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    let old_created = (real_now() - jiff::SignedDuration::from_hours(24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = 'daily'",
        rusqlite::params![old_created],
    )
    .unwrap();
    tick_planning(&conn, real_now()).unwrap();
    claim_due_occurrence(&conn, "daily", "daemon-a", 60, real_now()).unwrap();

    // Expire the lease by hand, then tick: recovery marks it failed.
    conn.execute(
        "UPDATE automation_occurrences SET lease_expires_at = '2020-01-01T00:00:00.000Z'",
        [],
    )
    .unwrap();
    let report = tick(&conn, real_now()).unwrap();
    assert_eq!(report.recovered, 1);

    let state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE automation_id = 'daily'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "failed");
}

#[test]
fn lease_is_expired_at_its_exact_deadline() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    let now = UtcTime::from_ymd_hms(2026, 8, 28, 10, 0, 0).unwrap();
    assert!(insert_claimed_occurrence(
        &conn,
        "deadline",
        "daily",
        "daemon",
        60,
        now - jiff::SignedDuration::from_mins(60),
    )
    .unwrap());

    assert_eq!(recover_expired_leases(&conn, now).unwrap(), 1);
    let state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'deadline'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "failed");
}

#[test]
fn does_not_fail_running_work_when_its_claim_lease_expires() {
    let (_temp, conn) = temp_store();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, scheduled_for, state, lease_owner, lease_expires_at,
             attempt, created_at, updated_at)
         VALUES ('occ-running', 'daily', '2020-01-01T00:00:00.000Z', 'running',
                 'daemon-a', '2020-01-01T01:00:00.000Z', 1,
                 '2020-01-01T00:00:00.000Z', '2020-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();

    assert_eq!(recover_expired_leases(&conn, real_now()).unwrap(), 0);
    let state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'occ-running'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "running");
}

#[test]
fn claim_failure_rolls_back_superseded_misfire_rows() {
    let (temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    conn.execute_batch(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'older-due', id, revision, definition_digest,
                '2026-08-28T08:00:00.000Z', 'scheduled', 'planned', 0,
                '2026-08-28T08:00:00.000Z', '2026-08-28T08:00:00.000Z'
         FROM automation_definitions WHERE id = 'daily';
         INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'latest-due', id, revision, definition_digest,
                '2026-08-28T09:00:00.000Z', 'scheduled', 'planned', 0,
                '2026-08-28T09:00:00.000Z', '2026-08-28T09:00:00.000Z'
         FROM automation_definitions WHERE id = 'daily';
         CREATE TRIGGER synthetic_claim_crash
         BEFORE UPDATE OF state ON automation_occurrences
         WHEN NEW.state = 'claimed'
          AND EXISTS (
              SELECT 1
              FROM automation_occurrences
              WHERE id = 'older-due' AND state = 'skipped'
          )
         BEGIN
             SELECT RAISE(ABORT, 'synthetic claim crash');
         END;",
    )
    .unwrap();

    let error = claim_due_occurrence(
        &conn,
        "daily",
        "daemon-a",
        60,
        UtcTime::from_ymd_hms(2026, 8, 28, 10, 0, 0).unwrap(),
    )
    .unwrap_err();

    assert!(error.contains("synthetic claim crash"), "{error}");
    drop(conn);
    let conn = coven_cli::internal::open_store(&temp.path().join("store.sqlite")).unwrap();
    let rows = conn
        .prepare(
            "SELECT id, state, lease_owner, attempt
             FROM automation_occurrences
             ORDER BY scheduled_for ASC",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        rows,
        vec![
            ("older-due".to_string(), "planned".to_string(), None, 0),
            ("latest-due".to_string(), "planned".to_string(), None, 0),
        ]
    );
}

#[test]
fn planning_failure_restarts_without_duplicate_or_missed_fences() {
    let (temp, conn) = temp_store();
    for id in ["a-planning", "b-planning"] {
        insert_definition(&conn, &definition(id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let now = real_now();
    let created_at = (now - jiff::SignedDuration::from_hours(24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id IN ('a-planning', 'b-planning')",
        [&created_at],
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER synthetic_planning_crash
         BEFORE INSERT ON automation_occurrences
         WHEN NEW.automation_id = 'a-planning'
         BEGIN
             SELECT RAISE(ABORT, 'synthetic planning crash');
         END;",
    )
    .unwrap();

    let interrupted = tick_planning(&conn, now).unwrap();

    assert_eq!(interrupted.planned.len(), 1);
    assert_eq!(interrupted.failed.len(), 1);
    assert!(interrupted.failed[0].contains("synthetic planning crash"));
    drop(conn);
    let conn = coven_cli::internal::open_store(&temp.path().join("store.sqlite")).unwrap();
    assert_eq!(
        conn.query_row(
            "SELECT automation_id FROM automation_occurrences",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "b-planning"
    );

    conn.execute_batch("DROP TRIGGER synthetic_planning_crash")
        .unwrap();
    let restarted = tick_planning(&conn, now).unwrap();
    assert_eq!(restarted.planned.len(), 1);
    assert_eq!(restarted.already_fenced, 1);
    assert!(restarted.failed.is_empty());
    let counts = conn
        .prepare(
            "SELECT automation_id, COUNT(*)
             FROM automation_occurrences
             GROUP BY automation_id
             ORDER BY automation_id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        counts,
        vec![("a-planning".to_string(), 1), ("b-planning".to_string(), 1),]
    );
}

#[test]
fn eligible_count_is_not_truncated_to_a_scheduler_page() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..105 {
        let id = format!("doctor-eligible-{index:03}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
        for (suffix, offset) in [("older", -2), ("latest", -1), ("future", 1)] {
            let at = iso(now + jiff::SignedDuration::from_secs(offset));
            conn.execute(
                "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, created_at, updated_at)
                VALUES (?1, ?2, ?3, ?3, ?3)",
                params![format!("{id}-{suffix}"), id, at],
            )
            .unwrap();
        }
    }
    let before = conn.total_changes();
    assert_eq!(eligible_occurrences(&conn, now, 100).unwrap().len(), 100);
    assert_eq!(eligible_occurrence_count(&conn, now).unwrap(), 105);
    assert_eq!(conn.total_changes(), before);
    assert!(conn.is_autocommit());
    conn.execute(
        "UPDATE automation_definitions SET status='PAUSED' WHERE id='doctor-eligible-000'",
        [],
    )
    .unwrap();
    conn.execute("INSERT INTO automation_retry_state (automation_id, consecutive_exhaustions, quarantined_at, failure_class, reason, updated_at)
        VALUES ('doctor-eligible-001', 1, ?1, 'runtime_error', 'synthetic test quarantine', ?1)", [iso(now)]).unwrap();
    conn.execute(
        "UPDATE automation_occurrences SET state='claimed' WHERE id='doctor-eligible-002-latest'",
        [],
    )
    .unwrap();
    assert_eq!(eligible_occurrence_count(&conn, now).unwrap(), 102);
    conn.execute("INSERT INTO automation_runs
        (id, automation_id, occurrence_id, status, started_at, timeout_at)
        VALUES ('doctor-retry', 'doctor-eligible-003', 'doctor-eligible-003-latest', 'running', ?1, ?2)",
        params![iso(now), iso(now + jiff::SignedDuration::from_secs(1))]).unwrap();
    conn.execute(
        "INSERT INTO automation_attempts
        (id, run_id, occurrence_id, attempt_number, adoption_key, occurrence_fence_generation,
         state, retry_classification, not_before, opened_at)
        VALUES ('doctor-retry', 'doctor-retry', 'doctor-eligible-003-latest', 1,
            'doctor-retry-key', 1, 'adopted', 'initial', ?1, ?2)",
        params![iso(now + jiff::SignedDuration::from_secs(1)), iso(now)],
    )
    .unwrap();
    assert_eq!(eligible_occurrence_count(&conn, now).unwrap(), 101);
    conn.execute(
        "UPDATE automation_attempts SET not_before=?1 WHERE id='doctor-retry'",
        [iso(now)],
    )
    .unwrap();
    conn.execute(
        "UPDATE automation_definitions SET status='PAUSED' WHERE id='doctor-eligible-003'",
        [],
    )
    .unwrap();
    assert_eq!(
        eligible_occurrence_count(&conn, now).unwrap(),
        102,
        "an already admitted retry can remain eligible on an inactive definition"
    );
    conn.execute(
        "UPDATE automation_runs SET timeout_at=?1 WHERE id='doctor-retry'",
        [iso(now)],
    )
    .unwrap();
    assert_eq!(
        eligible_occurrence_count(&conn, now).unwrap(),
        101,
        "the timeout boundary excludes the retry"
    );
    conn.execute(
        "INSERT INTO automation_runs(id, automation_id, status, started_at)
        VALUES ('doctor-overlap', 'doctor-eligible-004', 'running', ?1)",
        [iso(now)],
    )
    .unwrap();
    assert_eq!(eligible_occurrence_count(&conn, now).unwrap(), 100);

    conn.execute(
        "UPDATE automation_occurrences SET scheduled_for = ?1
        WHERE id = 'doctor-eligible-005-latest'",
        [format!(
            "{}\0PRIVATE-DOCTOR-SCHEDULE",
            iso(now - jiff::SignedDuration::from_secs(1))
        )],
    )
    .unwrap();
    let failure = eligible_occurrence_count(&conn, now).unwrap_err();
    assert!(!format!("{failure:#}").contains("PRIVATE-DOCTOR-SCHEDULE"));
    assert!(
        eligible_occurrences(&conn, now, 100).is_err(),
        "both projections must refuse malformed selected timestamps"
    );
}

#[test]
fn tick_claims_only_the_oldest_bounded_batch() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..65 {
        let automation_id = format!("load-{index:02}");
        insert_definition(
            &conn,
            &definition(&automation_id, "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
        )
        .unwrap();
        let occurrence_id = format!("occurrence-{index:02}");
        let scheduled_for = now - jiff::SignedDuration::from_secs(65 - i64::from(index));
        let scheduled_for = iso(scheduled_for);
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT ?1, id, revision, definition_digest, ?2,
                    'scheduled', 'planned', 0, ?3, ?3
             FROM automation_definitions
             WHERE id = ?4",
            rusqlite::params![occurrence_id, scheduled_for, iso(now), automation_id],
        )
        .unwrap();
    }

    let first = tick(&conn, now).unwrap();

    assert_eq!(first.claimed.len(), 64);
    assert_eq!(
        conn.query_row(
            "SELECT id FROM automation_occurrences WHERE state = 'planned'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "occurrence-64"
    );
    let second = tick(&conn, now).unwrap();
    assert_eq!(second.claimed, vec!["occurrence-64".to_string()]);
}

#[test]
fn tick_claims_ready_retry_before_newer_overlap_blocked_occurrence() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    insert_definition(
        &conn,
        &definition("retry-order", "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();
    let old_scheduled = iso(now - jiff::SignedDuration::from_mins(10));
    let new_scheduled = iso(now - jiff::SignedDuration::from_mins(5));
    conn.execute_batch(&format!(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'retry-old', id, revision, definition_digest, '{old_scheduled}',
                'scheduled', 'planned', 1, '{old_scheduled}', '{old_scheduled}'
         FROM automation_definitions WHERE id = 'retry-order';
         INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'newer-slot', id, revision, definition_digest, '{new_scheduled}',
                'scheduled', 'planned', 0, '{new_scheduled}', '{new_scheduled}'
         FROM automation_definitions WHERE id = 'retry-order';
         INSERT INTO automation_runs
            (id, automation_id, occurrence_id, status, started_at, timeout_at)
         VALUES
            ('retry-run', 'retry-order', 'retry-old', 'running',
             '{old_scheduled}', '{}');
         INSERT INTO automation_attempts
            (id, run_id, occurrence_id, attempt_number, adoption_key,
             occurrence_fence_generation, state, prior_attempt_number, prior_disposition,
             retry_classification, not_before, opened_at)
         VALUES
            ('retry-attempt', 'retry-run', 'retry-old', 2, 'retry-order-key', 1,
             'adopted', 1, 'failed', 'automatic_retry',
             '{old_scheduled}', '{old_scheduled}');",
        iso(now + jiff::SignedDuration::from_mins(20))
    ))
    .unwrap();

    let report = tick(&conn, now).unwrap();

    assert_eq!(report.claimed, vec!["retry-old".to_string()]);
    assert_eq!(
        conn.query_row(
            "SELECT state FROM automation_occurrences WHERE id = 'newer-slot'",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "planned"
    );
}

#[test]
fn tick_supersedes_stale_misfire_while_routine_is_busy() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    insert_definition(
        &conn,
        &definition("busy-misfire", "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();
    for (id, minutes, state) in [
        ("older-misfire", 10, "planned"),
        ("latest-misfire", 5, "planned"),
        ("active-occurrence", 1, "running"),
    ] {
        let scheduled_for = iso(now - jiff::SignedDuration::from_mins(minutes));
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT ?1, id, revision, definition_digest, ?2,
                    'scheduled', ?3, 0, ?2, ?2
             FROM automation_definitions WHERE id = 'busy-misfire'",
            params![id, scheduled_for, state],
        )
        .unwrap();
    }

    let report = tick(&conn, now).unwrap();

    assert!(report.claimed.is_empty());
    let states = conn
        .prepare(
            "SELECT id, state
             FROM automation_occurrences
             WHERE id IN ('older-misfire', 'latest-misfire')
             ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        states,
        vec![
            ("latest-misfire".to_string(), "planned".to_string()),
            ("older-misfire".to_string(), "skipped".to_string()),
        ]
    );
}

#[test]
fn tick_supersedes_only_the_oldest_bounded_misfire_batch() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    insert_definition(
        &conn,
        &definition("busy-backlog", "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();
    for index in 0..66 {
        let occurrence_id = format!("backlog-{index:02}");
        let scheduled_for = iso(now - jiff::SignedDuration::from_secs(67 - i64::from(index)));
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT ?1, id, revision, definition_digest, ?2,
                    'scheduled', 'planned', 0, ?2, ?2
             FROM automation_definitions WHERE id = 'busy-backlog'",
            params![occurrence_id, scheduled_for],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'backlog-running', id, revision, definition_digest, ?1,
                'scheduled', 'running', 1, ?1, ?1
         FROM automation_definitions WHERE id = 'busy-backlog'",
        [iso(now)],
    )
    .unwrap();

    tick(&conn, now).unwrap();

    let (skipped, planned): (i64, i64) = conn
        .query_row(
            "SELECT
                SUM(state = 'skipped'),
                SUM(state = 'planned')
             FROM automation_occurrences
             WHERE automation_id = 'busy-backlog'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((skipped, planned), (64, 2));

    tick(&conn, now).unwrap();
    let (skipped, planned): (i64, i64) = conn
        .query_row(
            "SELECT
                SUM(state = 'skipped'),
                SUM(state = 'planned')
             FROM automation_occurrences
             WHERE automation_id = 'busy-backlog'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((skipped, planned), (65, 1));
}

#[test]
fn planning_scans_a_bounded_rotating_definition_page() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..65 {
        let id = format!("planning-load-{index:02}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let created_at = iso(now - jiff::SignedDuration::from_hours(24));
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1",
        [&created_at],
    )
    .unwrap();

    let first = tick_planning(&conn, now).unwrap();
    assert_eq!(first.planned.len(), 64);
    assert_eq!(
        planning_cursor_definition_id(&conn).unwrap().as_deref(),
        Some("planning-load-63")
    );

    let second = tick_planning(&conn, now).unwrap();
    assert_eq!(second.planned.len(), 1);
    assert_eq!(second.already_fenced, 63);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM automation_occurrences", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        65
    );
}

#[test]
fn planning_cursor_failure_repeats_the_committed_page_before_advancing() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..65 {
        let id = format!("planning-restart-{index:02}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let created_at = iso(now - jiff::SignedDuration::from_hours(24));
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1",
        [&created_at],
    )
    .unwrap();
    conn.execute_batch(
        "CREATE TRIGGER synthetic_planning_cursor_crash
         BEFORE UPDATE ON automation_scheduler_planning_cursor
         BEGIN
             SELECT RAISE(ABORT, 'synthetic planning cursor crash');
         END;",
    )
    .unwrap();

    let error = tick_planning(&conn, now).unwrap_err();
    assert!(error
        .to_string()
        .contains("synthetic planning cursor crash"));
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM automation_occurrences", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        64
    );

    conn.execute_batch("DROP TRIGGER synthetic_planning_cursor_crash")
        .unwrap();
    let repeated = tick_planning(&conn, now).unwrap();
    assert!(repeated.planned.is_empty());
    assert_eq!(repeated.already_fenced, 64);
    let final_page = tick_planning(&conn, now).unwrap();
    assert_eq!(final_page.planned.len(), 1);
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM automation_occurrences", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap(),
        65
    );
}

#[test]
fn planning_cursor_recovers_when_its_singleton_row_is_missing() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..65 {
        let id = format!("planning-cursor-recovery-{index:02}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let created_at = iso(now - jiff::SignedDuration::from_hours(24));
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1",
        [&created_at],
    )
    .unwrap();
    conn.execute("DELETE FROM automation_scheduler_planning_cursor", [])
        .unwrap();

    let first = tick_planning(&conn, now).unwrap();
    assert_eq!(first.planned.len(), 64);
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM automation_scheduler_planning_cursor",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );

    let second = tick_planning(&conn, now).unwrap();
    assert_eq!(second.planned.len(), 1);
    assert_eq!(second.already_fenced, 63);
}

#[test]
fn bounded_planning_advances_past_invalid_and_paused_rows() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    insert_definition(
        &conn,
        &definition("planning-prefix-invalid", "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();
    conn.execute(
        "UPDATE automation_definitions
         SET definition_json = '{'
         WHERE id = 'planning-prefix-invalid'",
        [],
    )
    .unwrap();
    for index in 0..63 {
        let id = format!("planning-prefix-paused-{index:02}");
        insert_definition(&conn, &definition(&id, "PAUSED", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    for index in 0..2 {
        let id = format!("planning-tail-active-{index:02}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let created_at = iso(now - jiff::SignedDuration::from_hours(24));
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1",
        [&created_at],
    )
    .unwrap();

    let prefix = tick_planning(&conn, now).unwrap();
    assert!(prefix.planned.is_empty());
    assert_eq!(prefix.failed.len(), 1);

    let tail = tick_planning(&conn, now).unwrap();
    assert_eq!(tail.planned.len(), 2);
}

#[test]
fn scheduler_does_not_claim_an_unvisited_definition_stale_slot() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..65 {
        let id = format!("planning-claim-safety-{index:02}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }
    let created_at = iso(now - jiff::SignedDuration::from_hours(24));
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1",
        [&created_at],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for,
             kind, state, attempt, created_at, updated_at)
         SELECT 'unvisited-stale-slot', id, revision, definition_digest, ?1,
                'scheduled', 'planned', 0, ?1, ?1
         FROM automation_definitions
         WHERE id = 'planning-claim-safety-64'",
        [iso(now - jiff::SignedDuration::from_hours(2 * 24))],
    )
    .unwrap();

    tick(&conn, now).unwrap();
    let stale_state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences
             WHERE id = 'unvisited-stale-slot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_state, "planned");

    tick(&conn, now).unwrap();
    let stale_state: String = conn
        .query_row(
            "SELECT state FROM automation_occurrences
             WHERE id = 'unvisited-stale-slot'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stale_state, "skipped");
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM automation_occurrences
             WHERE automation_id = 'planning-claim-safety-64'
               AND state = 'claimed'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

#[test]
fn overlapping_planning_pass_cannot_regress_a_newer_cursor() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    for index in 0..130 {
        let id = format!("planning-cursor-cas-{index:03}");
        insert_definition(&conn, &definition(&id, "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    }

    tick_planning(&conn, now).unwrap();
    let stale_page = planning_definition_page(&conn).unwrap();
    tick_planning(&conn, now).unwrap();
    conn.execute(
        "UPDATE automation_scheduler_planning_cursor
         SET after_name = 'planning-cursor-cas-063',
             after_definition_id = 'planning-cursor-cas-063',
             revision = revision + 1
         WHERE id = 1",
        [],
    )
    .unwrap();
    assert_eq!(
        planning_cursor_definition_id(&conn).unwrap().as_deref(),
        Some("planning-cursor-cas-063")
    );

    advance_planning_cursor(&conn, &stale_page, None).unwrap();
    assert_eq!(
        planning_cursor_definition_id(&conn).unwrap().as_deref(),
        Some("planning-cursor-cas-063")
    );
}

#[test]
fn direct_claim_supersedes_only_one_bounded_batch() {
    let (_temp, conn) = temp_store();
    let now = real_now();
    insert_definition(
        &conn,
        &definition("bounded-direct-claim", "ACTIVE", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();
    for index in 0..130 {
        let occurrence_id = format!("bounded-direct-claim-{index:03}");
        let scheduled_for = iso(now - jiff::SignedDuration::from_secs(131 - i64::from(index)));
        conn.execute(
            "INSERT INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for,
                 kind, state, attempt, created_at, updated_at)
             SELECT ?1, id, revision, definition_digest, ?2,
                    'scheduled', 'planned', 0, ?2, ?2
             FROM automation_definitions WHERE id = 'bounded-direct-claim'",
            params![occurrence_id, scheduled_for],
        )
        .unwrap();
    }

    assert_eq!(
        claim_due_occurrence(&conn, "bounded-direct-claim", "daemon", 60, now).unwrap(),
        None
    );
    let (skipped, planned, claimed): (i64, i64, i64) = conn
        .query_row(
            "SELECT
                SUM(state = 'skipped'),
                SUM(state = 'planned'),
                SUM(state = 'claimed')
             FROM automation_occurrences
             WHERE automation_id = 'bounded-direct-claim'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((skipped, planned, claimed), (64, 66, 0));
}

#[test]
fn settles_claimed_work_but_never_planned() {
    let (_temp, conn) = temp_store();
    insert_definition(&conn, &definition("daily", "ACTIVE", "FREQ=DAILY;BYHOUR=9")).unwrap();
    let old_created = (real_now() - jiff::SignedDuration::from_hours(24)).millis_z();
    conn.execute(
        "UPDATE automation_definitions
         SET created_at = ?1, updated_at = ?1
         WHERE id = 'daily'",
        rusqlite::params![old_created],
    )
    .unwrap();
    tick_planning(&conn, real_now()).unwrap();

    let planned: String = conn
        .query_row(
            "SELECT id FROM automation_occurrences WHERE automation_id = 'daily'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!settle_occurrence(&conn, &planned, "succeeded", None, real_now()).unwrap());

    claim_due_occurrence(&conn, "daily", "daemon-a", 60, real_now()).unwrap();
    assert!(settle_occurrence(&conn, &planned, "succeeded", None, real_now()).unwrap());
}

#[test]
fn paused_routines_never_plan() {
    let (_temp, conn) = temp_store();
    insert_definition(
        &conn,
        &definition("paused", "PAUSED", "FREQ=DAILY;BYHOUR=9"),
    )
    .unwrap();

    let report = tick_planning(&conn, real_now()).unwrap();
    assert!(report.planned.is_empty());
    assert_eq!(report.paused_skipped, 1);
}
