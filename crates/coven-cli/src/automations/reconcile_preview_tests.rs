//! Tests for `run.reconcile.preview.v1` (#1909). Each fixture reaches its
//! state through the daemon's own writers, and every determination the
//! preview reports is checked against `occurrence.recover.v1` on an
//! identical copy of the store.

use crate::timestamp::UtcTime;
use rusqlite::Connection;
use serde_json::{json, Value};

use super::*;
use crate::api::NoopSessionRuntime;
use crate::automations::cancel_commands::{
    execute_occurrence_cancel, CancelExecution, OCCURRENCE_CANCEL_ACTION,
};
use crate::automations::definition::RoutineDefinition;
use crate::automations::occurrences::insert_claimed_occurrence;
use crate::automations::recovery::{
    execute_occurrence_recovery, RecoveryExecution, RECOVER_ACTION,
};
use crate::automations::runner::{
    dispatch_claimed_occurrences_with_clock, mark_active_attempts_for_restart_reconciliation,
    mark_unconfirmed_stop_for_recovery,
};
use crate::automations::store::insert_definition;

const OCCURRENCE: &str = "occurrence.notes-1";
const STATEMENT: &str = "PRIVATE-STATEMENT";

fn now() -> UtcTime {
    UtcTime::from_ymd_hms(2026, 10, 5, 9, 0, 0).unwrap()
}

/// A store whose routine `notes` has one running occurrence, dispatched at
/// `at` with a 30-minute deadline.
fn dispatched(at: UtcTime) -> (tempfile::TempDir, Connection, String) {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.sqlite");
    crate::store::initialize_store(&path).unwrap();
    let conn = crate::store::open_store(&path).unwrap();
    let routine = RoutineDefinition::from_json(&json!({
        "schemaVersion": 1, "id": "notes", "name": "Notes", "status": "ACTIVE",
        "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
        "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
        "cwd": temp.path().display().to_string(), "prompt": "PRIVATE-PROMPT"
    }))
    .unwrap();
    insert_definition(&conn, &routine).unwrap();
    assert!(insert_claimed_occurrence(&conn, OCCURRENCE, "notes", "daemon", 60, at).unwrap());
    let report =
        dispatch_claimed_occurrences_with_clock(&conn, &NoopSessionRuntime, at, || at).unwrap();
    let run_id = report.dispatched[0].clone();
    (temp, conn, run_id)
}

fn session_status(conn: &Connection, run_id: &str, status: &str) {
    conn.execute(
        "UPDATE sessions SET status = ?2
         WHERE id = (SELECT session_id FROM automation_runs WHERE id = ?1)",
        rusqlite::params![run_id, status],
    )
    .unwrap();
}

/// A runtime that never confirms a stop.
struct UnconfirmedStops;

impl crate::api::SessionRuntime for UnconfirmedStops {
    fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> anyhow::Result<()> {
        Ok(())
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
        anyhow::bail!("the runtime did not confirm the stop")
    }
}

/// How a fixture run reached the state the preview reads.
#[derive(Clone, Copy, Debug)]
enum Shape {
    /// A timeout stop was never confirmed and a restart lost the session.
    UnconfirmedStop,
    /// The owner cancelled; the runtime never confirmed the stop, so the
    /// cancellation's stop fence still owns the run.
    UnconfirmedCancellation,
    /// The same, read after the fence's execution window closed.
    ExpiredStopFence,
    /// The daemon shut down while the attempt ran.
    Restart,
    /// An unconfirmed stop whose session is still running.
    SessionLive,
    /// An unconfirmed stop read after the run's deadline.
    DeadlinePassed,
    /// An unconfirmed stop whose routine was paused.
    RoutinePaused,
    /// An unconfirmed stop on the run's last permitted attempt.
    AttemptsExhausted,
    /// An unconfirmed stop with a cancellation still being reconciled.
    CancelPending,
    /// A run still running, not held.
    Running,
    /// A run the owner already settled `failed`.
    Settled,
}

const SHAPES: [Shape; 11] = [
    Shape::UnconfirmedStop,
    Shape::UnconfirmedCancellation,
    Shape::ExpiredStopFence,
    Shape::Restart,
    Shape::SessionLive,
    Shape::DeadlinePassed,
    Shape::RoutinePaused,
    Shape::AttemptsExhausted,
    Shape::CancelPending,
    Shape::Running,
    Shape::Settled,
];

/// Builds `shape`'s store and returns it with its run and the instant to
/// read it at.
fn fixture(shape: Shape) -> (tempfile::TempDir, Connection, String, UtcTime) {
    let unconfirmed = |at| {
        let (temp, conn, run_id) = dispatched(at);
        mark_unconfirmed_stop_for_recovery(&conn, &run_id, "PRIVATE-FAILURE-TEXT", at).unwrap();
        session_status(&conn, &run_id, "orphaned");
        (temp, conn, run_id)
    };
    match shape {
        Shape::UnconfirmedStop => {
            let (temp, conn, run_id) = unconfirmed(now());
            (temp, conn, run_id, now())
        }
        Shape::UnconfirmedCancellation | Shape::ExpiredStopFence => {
            // Cancellation fences stops on the real clock.
            let at = UtcTime::now();
            let (temp, conn, run_id) = dispatched(at);
            let CancelExecution::Success { payload, .. } = execute_occurrence_cancel(
                &conn,
                &UnconfirmedStops,
                json!({"action": OCCURRENCE_CANCEL_ACTION, "adoptionKey": "adopt:cancel:unconfirmed",
                    "occurrenceId": OCCURRENCE, "reason": "PRIVATE-CANCEL-REASON"}),
                at,
            )
            .unwrap() else {
                panic!("the cancellation was refused");
            };
            assert_eq!(payload["status"], json!("recovery_required"));
            crate::store::mark_running_sessions_orphaned(&conn, &at.millis_z()).unwrap();
            let read_at = match shape {
                Shape::ExpiredStopFence => {
                    let expires: String = conn
                        .query_row(
                            "SELECT execution_expires_at FROM automation_stop_fences
                             WHERE run_id = ?1",
                            [&run_id],
                            |row| row.get(0),
                        )
                        .unwrap();
                    crate::timestamp::parse_rfc3339(&expires).unwrap()
                        + jiff::SignedDuration::from_secs(1)
                }
                _ => at,
            };
            (temp, conn, run_id, read_at)
        }
        Shape::Restart => {
            let (temp, conn, run_id) = dispatched(now());
            assert_eq!(
                mark_active_attempts_for_restart_reconciliation(&conn, now()).unwrap(),
                1
            );
            session_status(&conn, &run_id, "orphaned");
            (temp, conn, run_id, now())
        }
        Shape::SessionLive => {
            let (temp, conn, run_id) = unconfirmed(now());
            session_status(&conn, &run_id, "running");
            (temp, conn, run_id, now())
        }
        Shape::DeadlinePassed => {
            let (temp, conn, run_id) = unconfirmed(now());
            (
                temp,
                conn,
                run_id,
                now() + jiff::SignedDuration::from_hours(1),
            )
        }
        Shape::RoutinePaused => {
            let (temp, conn, run_id) = unconfirmed(now());
            conn.execute(
                "UPDATE automation_definitions SET lifecycle_state = 'paused' WHERE id = 'notes'",
                [],
            )
            .unwrap();
            (temp, conn, run_id, now())
        }
        Shape::AttemptsExhausted => {
            // A settled attempt is immutable, so the cap is set before the
            // stop that leaves it ambiguous.
            let (temp, conn, run_id) = dispatched(now());
            conn.execute(
                "UPDATE automation_attempts
                 SET attempt_number = 10, prior_attempt_number = 9,
                     prior_disposition = 'ambiguous'
                 WHERE run_id = ?1",
                [&run_id],
            )
            .unwrap();
            mark_unconfirmed_stop_for_recovery(&conn, &run_id, "PRIVATE-FAILURE-TEXT", now())
                .unwrap();
            session_status(&conn, &run_id, "orphaned");
            (temp, conn, run_id, now())
        }
        Shape::CancelPending => {
            let (temp, conn, run_id) = unconfirmed(now());
            conn.execute(
                "INSERT INTO automation_cancellations (
                    adoption_key, request_digest, automation_id, run_id, attempt_id,
                    session_id, scope, requested_by_json, state, requested_at,
                    execution_expires_at
                 ) SELECT 'adopt:cancel:pending', 'digest', 'notes', run_id, id,
                          session_id, 'run', '{}', 'requested',
                          '2026-10-05T09:00:00.000Z', '2026-10-05T09:10:00.000Z'
                   FROM automation_attempts WHERE run_id = ?1",
                [&run_id],
            )
            .unwrap();
            (temp, conn, run_id, now())
        }
        Shape::Running => {
            let (temp, conn, run_id) = dispatched(now());
            (temp, conn, run_id, now())
        }
        Shape::Settled => {
            let (temp, conn, run_id) = unconfirmed(now());
            let RecoveryExecution::Success { .. } = execute_occurrence_recovery(
                &conn,
                recover_request("adopt:recover:settled", "failed_deterministic"),
                now(),
            )
            .unwrap() else {
                panic!("the settling recovery was refused");
            };
            (temp, conn, run_id, now())
        }
    }
}

fn recover_request(key: &str, determination: &str) -> Value {
    json!({
        "action": RECOVER_ACTION, "adoptionKey": key, "occurrenceId": OCCURRENCE,
        "evidenceDetermination": determination, "statement": STATEMENT
    })
}

fn previewed(conn: &Connection, run_id: &str, at: UtcTime) -> Value {
    match preview(conn, run_id, at).unwrap() {
        Lookup::Found(preview) => preview,
        Lookup::NotFound => panic!("run `{run_id}` was not found"),
    }
}

/// A byte-identical copy of `conn`'s store.
fn twin(conn: &Connection, temp: &tempfile::TempDir, name: &str) -> Connection {
    let path = temp.path().join(name);
    conn.execute("VACUUM INTO ?1", [path.display().to_string()])
        .unwrap();
    crate::store::open_store(&path).unwrap()
}

/// Every row of every table, as sorted text.
fn store_snapshot(conn: &Connection) -> Vec<String> {
    let tables = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut snapshot = Vec::new();
    for table in tables {
        let mut statement = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns = statement.column_count();
        let mut rows = statement
            .query_map([], |row| {
                (0..columns)
                    .map(|index| {
                        row.get::<_, rusqlite::types::Value>(index)
                            .map(|value| format!("{value:?}"))
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .map(|row| format!("{table}: {}", row.unwrap().join(" | ")))
            .collect::<Vec<_>>();
        rows.sort();
        snapshot.push(format!("{table}: {} rows", rows.len()));
        snapshot.extend(rows);
    }
    snapshot
}

#[test]
fn each_determination_previewed_is_what_the_command_does_to_an_identical_store() {
    for shape in SHAPES {
        let (temp, conn, run_id, at) = fixture(shape);
        let preview = previewed(&conn, &run_id, at);
        let determinations = preview["determinations"].as_array().unwrap();
        // A run with an occurrence is previewed for both determinations.
        assert_eq!(
            determinations
                .iter()
                .map(|entry| entry["determination"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["failed_deterministic", "retry_with_new_attempt"],
            "{shape:?}"
        );
        for (index, entry) in determinations.iter().enumerate() {
            let determination = entry["determination"].as_str().unwrap();
            let store = twin(&conn, &temp, &format!("twin-{index}.sqlite"));
            let key = format!("adopt:recover:twin:{index}");
            match execute_occurrence_recovery(&store, recover_request(&key, determination), at)
                .unwrap()
            {
                RecoveryExecution::Success { payload, .. } => {
                    assert_eq!(entry["accepted"], true, "{shape:?} {determination}");
                    assert_eq!(
                        entry["resultingState"], payload["status"],
                        "{shape:?} {determination}"
                    );
                    let state: String = store
                        .query_row(
                            "SELECT state FROM automation_occurrences WHERE id = ?1",
                            [OCCURRENCE],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(entry["resultingState"], state, "{shape:?} {determination}");
                }
                RecoveryExecution::Rejected(error) => {
                    assert_eq!(entry["accepted"], false, "{shape:?} {determination}");
                    assert_eq!(
                        entry["refusalCode"],
                        serde_json::to_value(error.code()).unwrap(),
                        "{shape:?} {determination}"
                    );
                    assert!(entry.get("resultingState").is_none(), "{shape:?}");
                }
            }
        }
    }
}

fn findings(preview: &Value) -> Vec<&str> {
    preview["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding.as_str().unwrap())
        .collect()
}

#[test]
fn each_hold_cause_gets_its_finding() {
    let expected: [(Shape, &[&str]); 9] = [
        (
            Shape::UnconfirmedStop,
            &["attempt_ambiguous", "session_orphaned"],
        ),
        (
            Shape::UnconfirmedCancellation,
            &["attempt_ambiguous", "session_orphaned", "stop_fence_live"],
        ),
        (
            Shape::ExpiredStopFence,
            // The fence's execution lease ends before the run's deadline.
            &[
                "attempt_ambiguous",
                "session_orphaned",
                "stop_fence_expired",
            ],
        ),
        (
            Shape::Restart,
            &["restart_reconciliation_pending", "session_orphaned"],
        ),
        (Shape::SessionLive, &["attempt_ambiguous", "session_live"]),
        (
            Shape::DeadlinePassed,
            &["attempt_ambiguous", "session_orphaned", "deadline_passed"],
        ),
        (
            Shape::RoutinePaused,
            &[
                "attempt_ambiguous",
                "session_orphaned",
                "routine_not_active",
            ],
        ),
        (
            Shape::AttemptsExhausted,
            &[
                "attempt_ambiguous",
                "session_orphaned",
                "attempts_exhausted",
            ],
        ),
        (
            Shape::CancelPending,
            &["cancel_pending", "attempt_ambiguous", "session_orphaned"],
        ),
    ];
    for (shape, codes) in expected {
        let (_temp, conn, run_id, at) = fixture(shape);
        let preview = previewed(&conn, &run_id, at);
        assert_eq!(preview["held"], true, "{shape:?}");
        assert_eq!(findings(&preview), codes, "{shape:?}");
        // Stored rows never prove what the ambiguous work did outside.
        assert_eq!(preview["externalEffect"], "undetermined", "{shape:?}");
    }
}

#[test]
fn a_restart_hold_refuses_every_determination_until_startup_reconciles_it() {
    let (_temp, conn, run_id, at) = fixture(Shape::Restart);
    let preview = previewed(&conn, &run_id, at);
    for entry in preview["determinations"].as_array().unwrap() {
        assert_eq!(entry["accepted"], false, "{entry}");
        assert_eq!(entry["refusalCode"], "ILLEGAL_TRANSITION", "{entry}");
    }
}

#[test]
fn a_run_that_is_not_held_has_no_findings_and_no_accepted_determination() {
    for (shape, run_status, occurrence_state) in [
        (Shape::Running, "running", "running"),
        (Shape::Settled, "failed", "failed"),
    ] {
        let (_temp, conn, run_id, at) = fixture(shape);
        let preview = previewed(&conn, &run_id, at);
        assert_eq!(preview["held"], false, "{shape:?}");
        assert_eq!(preview["runStatus"], run_status, "{shape:?}");
        assert_eq!(preview["occurrenceState"], occurrence_state, "{shape:?}");
        assert_eq!(preview["findings"], json!([]), "{shape:?}");
        assert_eq!(preview["externalEffect"], Value::Null, "{shape:?}");
        assert!(
            preview["determinations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["accepted"] == false),
            "{shape:?}: {preview}"
        );
    }
}

#[test]
fn the_preview_writes_nothing() {
    for shape in SHAPES {
        let (_temp, conn, run_id, at) = fixture(shape);
        let before = store_snapshot(&conn);
        previewed(&conn, &run_id, at);
        assert!(matches!(
            preview(&conn, "run.none", at).unwrap(),
            Lookup::NotFound
        ));
        assert_eq!(store_snapshot(&conn), before, "{shape:?}");
        assert!(conn.is_autocommit(), "{shape:?}: the snapshot stayed open");
    }
}

#[test]
fn the_preview_carries_ids_states_and_codes_only() {
    for shape in SHAPES {
        let (_temp, conn, run_id, at) = fixture(shape);
        let preview = previewed(&conn, &run_id, at);
        let mut keys: Vec<&str> = preview
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "attempt",
                "automationId",
                "determinations",
                "externalEffect",
                "findings",
                "held",
                "observedAt",
                "occurrenceId",
                "occurrenceState",
                "runId",
                "runStatus",
                "sessionStatus",
            ],
            "{shape:?}"
        );
        assert_eq!(preview["runId"], run_id.as_str());
        assert_eq!(preview["occurrenceId"], OCCURRENCE);
        assert_eq!(preview["automationId"], "notes");
        assert_eq!(preview["observedAt"], at.millis_z());
        let text = preview.to_string();
        let session: Option<String> = conn
            .query_row(
                "SELECT session_id FROM automation_attempts WHERE run_id = ?1
                 ORDER BY attempt_number DESC LIMIT 1",
                [&run_id],
                |row| row.get(0),
            )
            .unwrap();
        for private in [
            "PRIVATE-FAILURE-TEXT",
            "PRIVATE-CANCEL-REASON",
            "PRIVATE-PROMPT",
            STATEMENT,
            "adopt:",
            "daemon",
            "shutdown",
        ] {
            assert!(!text.contains(private), "{shape:?} leaks {private}: {text}");
        }
        if let Some(session) = session {
            assert!(!text.contains(&session), "{shape:?} leaks the session id");
        }
    }
}

#[test]
fn an_unknown_run_is_not_found() {
    let (_temp, conn, _, at) = fixture(Shape::UnconfirmedStop);
    assert!(matches!(
        preview(&conn, "run.none", at).unwrap(),
        Lookup::NotFound
    ));
}

#[test]
fn the_action_validates_its_request_and_types_an_unknown_run() {
    use crate::control_plane::route_action;
    let (_temp, conn, run_id, _) = fixture(Shape::UnconfirmedStop);
    let before = store_snapshot(&conn);
    let (status, response) = route_action(
        json!({"action": ACTION, "runId": run_id}),
        &conn,
        &NoopSessionRuntime,
    );
    assert_eq!(status, 200, "{response:?}");
    let payload = response.event.unwrap().payload;
    let preview = &payload["reconcile"];
    assert_eq!(preview["runId"], run_id.as_str());
    assert_eq!(preview["held"], true);

    let (status, response) = route_action(
        json!({"action": ACTION, "runId": "run.none"}),
        &conn,
        &NoopSessionRuntime,
    );
    assert_eq!(status, 404);
    let error = response.error.unwrap();
    assert_eq!(error["code"], "NOT_FOUND");
    assert_eq!(error["message"], "no run `run.none`");

    for body in [
        json!({"action": ACTION}),
        json!({"action": ACTION, "runId": ""}),
        json!({"action": ACTION, "runId": 7}),
        json!({"action": ACTION, "runId": run_id, "extra": true}),
    ] {
        let (status, response) = route_action(body.clone(), &conn, &NoopSessionRuntime);
        assert_eq!(status, 400, "{body}");
        assert_eq!(
            response.error.unwrap()["code"],
            "VALIDATION_FAILED",
            "{body}"
        );
    }

    assert_eq!(store_snapshot(&conn), before);
}

#[test]
fn a_plain_run_is_previewed_without_reading_authority_keys() {
    // Settlement reads the terminal-observer keys only for a Runtime
    // Authority run, so an unreadable key table never stops a plain one.
    let (_temp, conn, run_id, at) = fixture(Shape::UnconfirmedStop);
    conn.execute_batch("CREATE TABLE automation_authority_keys (unreadable TEXT);")
        .unwrap();
    assert!(crate::automations::authority_keys::trusted_keys(
        &conn,
        crate::automations::authority_keys::AuthorityKeyRole::TerminalObserver
    )
    .is_err());
    assert_eq!(previewed(&conn, &run_id, at)["held"], true);
}

#[test]
fn observer_rotation_and_new_evidence_cannot_split_a_preview_snapshot() {
    use crate::automations::authority_keys::{rotate_signing_key, AuthorityKeyRole};
    use crate::automations::contract::types::TerminalOutcome;
    use crate::automations::terminal_observer::{
        self,
        test_support::{ended_at, seed, RUN_ID, SESSION_ID},
        Recorded,
    };

    let home = tempfile::tempdir().unwrap();
    let reader = seed(home.path(), true);
    reader.pragma_update(None, "journal_mode", "WAL").unwrap();
    let writer =
        crate::store::open_initialized_store(&home.path().join(crate::STORE_FILE_NAME)).unwrap();
    let at = ended_at();
    let rotation = at - jiff::SignedDuration::from_secs(1);
    assert_eq!(
        mark_active_attempts_for_restart_reconciliation(&reader, rotation).unwrap(),
        1
    );
    let changes = reader.total_changes();
    let before = previewed(&reader, RUN_ID, at);
    assert_eq!(before["findings"][1], "terminal_evidence_missing");

    // Commit the rotation and the signed ending on a second connection
    // after the first has read its keys but before it reads the evidence.
    let Lookup::Found(during) = preview_with_key_loader(&reader, RUN_ID, at, |conn| {
        let keys = observer_keys(conn)?;
        rotate_signing_key(
            &writer,
            home.path(),
            AuthorityKeyRole::TerminalObserver,
            rotation,
        )
        .unwrap();
        let ending = writer.unchecked_transaction().unwrap();
        assert!(crate::store::update_session_terminal_if_active(
            &ending,
            SESSION_ID,
            "completed",
            Some(0),
            &at.millis_z()
        )
        .unwrap());
        assert_eq!(
            terminal_observer::record(&ending, SESSION_ID, TerminalOutcome::Succeeded, at),
            Recorded::Stored
        );
        ending.commit().unwrap();
        Ok(keys)
    })
    .unwrap() else {
        panic!("held run disappeared");
    };

    let after = previewed(&reader, RUN_ID, at);
    assert_eq!(after["sessionStatus"], "completed");
    assert_eq!(after["findings"][1], "terminal_evidence_unknown");
    assert_eq!(reader.total_changes(), changes);
    assert_eq!(during, before);
}
