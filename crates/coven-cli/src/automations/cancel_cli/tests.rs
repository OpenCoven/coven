use super::*;
use crate::api::{SessionLaunch, SessionRuntime};
use crate::timestamp::UtcTime;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
struct Runtime {
    kills: AtomicUsize,
    unconfirmed: bool,
}

impl SessionRuntime for Runtime {
    fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
        Ok(())
    }
    fn send_input(&self, _: &str, _: &Value) -> Result<()> {
        Ok(())
    }
    fn kill_session(&self, _: &str) -> Result<()> {
        self.kills.fetch_add(1, Ordering::SeqCst);
        if self.unconfirmed {
            bail!("private sentinel");
        }
        Ok(())
    }
}

#[test]
fn dropped_answer_replays_one_terminal_event_and_one_cli_adoption() {
    for (unconfirmed, expected) in [(false, Outcome::Cancelled), (true, Outcome::Recovery)] {
        use crate::automations::{
            definition::RoutineDefinition, occurrences::insert_claimed_occurrence,
            runner::dispatch_claimed_occurrences_with_clock, store::insert_definition,
        };
        let temp = tempfile::tempdir().unwrap();
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        let runtime = Runtime {
            unconfirmed,
            ..Runtime::default()
        };
        let definition = RoutineDefinition::from_json(&json!({
            "schemaVersion": 1, "id": "notes", "name": "Notes", "status": "ACTIVE",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
            "cwd": temp.path().display().to_string(), "prompt": "private sentinel"
        }))
        .unwrap();
        insert_definition(&conn, &definition).unwrap();
        insert_claimed_occurrence(&conn, "occ.notes-1", "notes", "daemon", 60, UtcTime::now())
            .unwrap();
        let id =
            dispatch_claimed_occurrences_with_clock(&conn, &runtime, UtcTime::now(), UtcTime::now)
                .unwrap()
                .dispatched[0]
                .clone();
        let route = |request: &Value| {
            let (status, body) =
                crate::control_plane::route_action(request.clone(), &conn, &runtime);
            Some((status, serde_json::to_value(body).unwrap()))
        };
        let lost = execute(&id, None, |request| {
            let answer = route(request);
            if request["action"] == ACTION {
                assert_eq!(answer.unwrap().1["result"]["outcome"], "committed");
                None
            } else {
                answer
            }
        })
        .unwrap_err()
        .to_string();
        assert!(
            lost.contains("outcome is unknown")
                && lost.contains(&format!("coven automations run {id}")),
            "{lost}"
        );
        for _ in 0..2 {
            assert_eq!(execute(&id, None, route).unwrap(), expected);
        }
        let changed = execute(&id, Some("cancelled by the owner"), route)
            .unwrap_err()
            .to_string();
        assert!(changed.contains("same reason"), "{changed}");
        assert_eq!(runtime.kills.load(Ordering::SeqCst), 1);
        let count = |sql| conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
        for key in ["cli-cancel-%", "rc:%"] {
            let adoptions: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM automation_command_adoptions
                 WHERE command = 'run.cancel.v1' AND adoption_key LIKE ?1",
                    [key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(adoptions, 1);
        }
        let terminal = count(
            "SELECT COUNT(*) FROM automation_events
             WHERE json_extract(event_json, '$.kind') = 'run.transitioned'
               AND json_extract(event_json, '$.payload.to') = 'cancelled'",
        );
        assert_eq!(terminal, i64::from(!unconfirmed));
    }
}

fn read(status: &str, automation: &str) -> (u16, Value) {
    (
        200,
        json!({"ok": true, "accepted": true, "status": "completed", "action": GET, "event": {"action": GET, "payload": {"run": {
            "id": "run-1", "status": status, "automationId": automation,
            "occurrenceId": format!("occ-{automation}"),
            "sessionId": "private sentinel", "leaseOwner": "private sentinel"
        }}}}),
    )
}

fn answer(request: &Value, status: &str) -> (u16, Value) {
    let body = json!({
        "runId": "run-1", "status": status, "attemptId": "private sentinel",
        "runtimeCorrelation": {"sessionId": "private sentinel"}
    });
    (
        200,
        json!({"action": ACTION, "ok": true, "accepted": true, "status": "completed", "result": {
        "schemaVersion": "coven.automations.v1", "command": "run.cancel.v1", "outcome": "committed",
        "adoptionKey": request["envelope"]["adoptionKey"], "result": body
    }, "event": {"action": "coven.automations.run.cancel.v1", "payload": body}}),
    )
}

fn rejected(request: &Value, code: &str, status: u16) -> (u16, Value) {
    let error = json!({"code": code, "httpStatus": status, "message": "private sentinel", "retryable": false});
    (
        status,
        json!({"action": ACTION, "ok": false, "accepted": false, "status": "rejected", "error": error, "result": {
            "schemaVersion": "coven.automations.v1", "command": "run.cancel.v1", "outcome": "rejected",
            "adoptionKey": request["envelope"]["adoptionKey"], "error": error
        }}),
    )
}

#[test]
fn pending_reuses_the_same_envelope_and_recovery_points_to_preview() {
    let mut requests = Vec::new();
    for expected in [Outcome::Pending, Outcome::Pending, Outcome::Recovery] {
        let result = execute("run-1", Some("private sentinel"), |request| {
            if request["action"] == GET {
                return Some(read("running", "notes"));
            }
            requests.push(request.clone());
            Some(if expected == Outcome::Pending {
                rejected(request, "CANCEL_PENDING", 409)
            } else {
                answer(request, "recovery_required")
            })
        })
        .unwrap();
        assert_eq!(result, expected);
        for json in [false, true] {
            let text = result.render("run-1", json);
            assert!(
                !text.contains("sentinel")
                    && !text.contains("cancelled")
                    && !text.contains("cli-cancel-"),
                "{text}"
            );
            if expected == Outcome::Recovery {
                assert!(text.contains("coven automations reconcile run-1 --dry-run"));
            } else {
                assert!(text.contains("pending"));
            }
        }
    }
    assert_eq!(requests.len(), 3);
    assert!(requests.iter().all(|r| r == &requests[0]));
    assert_eq!(
        requests[0]["envelope"]["payload"],
        json!({"runId": "run-1", "reason": "private sentinel"})
    );
}

#[test]
fn mission_and_malformed_reads_cannot_reach_a_cancel() {
    let mission = crate::automations::missions::mission_id_for("adopt:mission:fixture");
    for automation in [mission.as_str(), ""] {
        let error = execute("run-1", None, |request| {
            assert_eq!(request["action"], GET);
            Some(read("running", automation))
        })
        .unwrap_err()
        .to_string();
        assert!(!error.contains("sentinel"));
        if !automation.is_empty() {
            assert!(error.contains("coven missions cancel"));
        }
    }
}

#[test]
fn stale_race_is_reported_from_a_fresh_read_without_copying_daemon_text() {
    let mut reads = 0;
    let error = execute("run-1", None, |request| {
        if request["action"] == GET {
            reads += 1;
            return Some(read(
                if reads == 1 { "running" } else { "succeeded" },
                "notes",
            ));
        }
        Some(rejected(request, "ILLEGAL_TRANSITION", 422))
    })
    .unwrap_err()
    .to_string();
    assert_eq!(reads, 2);
    assert!(
        error.contains("already settled") && error.contains("succeeded"),
        "{error}"
    );
    assert!(!error.contains("sentinel") && !error.contains("cancelled"));
}

#[test]
fn uncorrelated_and_malformed_successes_are_unknown() {
    for pointer in [
        "/result/adoptionKey",
        "/result/command",
        "/result/result/runId",
        "/event/payload/status",
        "/action",
        "/result/outcome",
        "/accepted",
    ] {
        let error = execute("run-1", None, |request| {
            if request["action"] == GET {
                return Some(read("running", "notes"));
            }
            let (status, mut response) = answer(request, "cancelled");
            *response.pointer_mut(pointer).unwrap() = json!("private sentinel");
            Some((status, response))
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("outcome is unknown") && !error.contains("sentinel"),
            "{error}"
        );
    }
}

#[test]
fn only_the_confirmed_status_and_validated_id_are_rendered() {
    let outcome = execute("run-1", Some("private sentinel"), |request| {
        if request["action"] == GET {
            Some(read("running", "notes"))
        } else {
            Some(answer(request, "cancelled"))
        }
    })
    .unwrap();
    assert_eq!(
        outcome.render("run-1", false),
        "Automation run run-1 was cancelled."
    );
    assert_eq!(
        serde_json::from_str::<Value>(&outcome.render("run-1", true)).unwrap(),
        json!({"schemaVersion": "coven.automations.cancel.v1", "runId": "run-1", "status": "cancelled"})
    );
}
