#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

use std::process::Command;

#[cfg(any(unix, windows))]
#[test]
fn inspection_reads_real_daemon_records_without_mutating_them() -> anyhow::Result<()> {
    use coven_client::{DaemonClient, DaemonEndpoint};
    use serde_json::{json, Value};
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    // Short socket path on macOS; no real home, provider, or harness is used.
    #[cfg(unix)]
    let temp = tempfile::tempdir_in("/tmp")?;
    #[cfg(windows)]
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("home");
    let log = temp.path().join("daemon.log");
    let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
    #[cfg(unix)]
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
        .args(["daemon", "serve"])
        .env("COVEN_HOME", &home)
        .env("HOME", temp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log)?);
    let mut daemon = Daemon(command.spawn_serialized()?);
    let started = Instant::now();
    let mut client = loop {
        if let Ok(endpoint) = DaemonEndpoint::discover(&home) {
            let mut client = DaemonClient::new(endpoint);
            if client.health().is_ok() {
                break client;
            }
        }
        // Hang guard only: readiness is proven by the authenticated health response.
        anyhow::ensure!(
            daemon.0.try_wait()?.is_none() && started.elapsed() < Duration::from_secs(120),
            "fixture daemon failed readiness after {:?}: {}",
            started.elapsed(),
            std::fs::read_to_string(&log)?
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let created = client.request_json(
        "POST",
        "/api/v1/actions",
        Some(&json!({
            "action": "coven.automations.definition.create.v1", "adoptionKey": "inspection-fixture",
            "definition": {"schemaVersion": 1, "id": "inspection", "name": "Inspection fixture",
                "status": "PAUSED", "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc",
                "misfire": "latest", "overlap": "forbid", "timeoutMinutes": 30,
                "runtime": "coven-code", "prompt": "private diagnostic sentinel"}
        })),
    )?;
    assert_eq!(created.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&created.body)?["result"]["outcome"],
        "committed"
    );
    // Seed terminal history only in this disposable store. The paused definition
    // and terminal occurrence cannot schedule or launch any runtime.
    let conn = rusqlite::Connection::open(home.join("coven.sqlite3"))?;
    conn.busy_timeout(Duration::from_secs(30))?;
    conn.execute_batch("INSERT INTO automation_occurrences
        (id, automation_id, automation_revision, scheduled_for, kind, state, attempt, created_at, updated_at)
        SELECT 'occurrence-1', id, revision, '2026-10-18T00:00:00Z', 'manual', 'failed', 1,
            '2026-10-18T00:00:00Z', '2026-10-18T00:00:00Z' FROM automation_definitions WHERE id = 'inspection';
        INSERT INTO automation_runs
        (id, automation_id, automation_revision, occurrence_id, status, started_at, finished_at, log_json)
        SELECT 'run-1', automation_id, automation_revision, id, 'failed', '2026-10-18T00:00:00Z',
            '2026-10-18T00:00:01Z', 'private diagnostic sentinel' FROM automation_occurrences WHERE id = 'occurrence-1';
        INSERT INTO automation_attempts
        (id, run_id, occurrence_id, attempt_number, adoption_key, occurrence_fence_generation,
            dispatch_generation, state, failure_class, retry_classification, not_before, opened_at, settled_at, state_reason)
        VALUES ('attempt-1', 'run-1', 'occurrence-1', 1, 'private diagnostic sentinel', 1, 1,
            'failed', 'runtime_error', 'initial', '2026-10-18T00:00:00Z', '2026-10-18T00:00:00Z',
            '2026-10-18T00:00:01Z', 'private diagnostic sentinel');")?;
    let snapshot = || -> anyhow::Result<Vec<String>> {
        let mut snapshot = Vec::new();
        for table in [
            "automation_definitions",
            "automation_runs",
            "automation_attempts",
            "automation_occurrences",
            "automation_command_adoptions",
            "automation_events",
        ] {
            let mut statement = conn.prepare(&format!("SELECT * FROM {table}"))?;
            let columns = statement.column_count();
            let rows = statement.query_map([], |row| {
                (0..columns)
                    .map(|column| row.get::<_, rusqlite::types::Value>(column))
                    .collect::<rusqlite::Result<Vec<_>>>()
            })?;
            for row in rows {
                snapshot.push(format!("{table}: {:?}", row?));
            }
        }
        snapshot.sort();
        Ok(snapshot)
    };
    let before = snapshot()?;
    for (args, key) in [
        (vec!["status", "--json"], "scheduler"),
        (vec!["occurrence", "occurrence-1", "--json"], "occurrence"),
        (vec!["run", "run-1", "--json"], "run"),
        (vec!["attempts", "run-1", "--json"], "attempts"),
        (
            vec!["reconcile", "run-1", "--dry-run", "--json"],
            "reconcile",
        ),
        (vec!["explain", "inspection", "--json"], "explanation"),
        (
            vec![
                "schedule",
                "--from",
                "2026-10-18T00:00:00Z",
                "--to",
                "2026-10-20T00:00:00Z",
                "--automation",
                "inspection",
                "--dry-run",
                "--json",
            ],
            "preview",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_coven"))
            .arg("automations")
            .args(&args)
            .env("COVEN_HOME", &home)
            .output_serialized()?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let body = String::from_utf8(output.stdout)?;
        assert!(!body.contains("private diagnostic sentinel"));
        let body: Value = serde_json::from_str(&body)?;
        assert_eq!(body["schemaVersion"], "coven.automations.inspection.v1");
        assert!(body.get(key).is_some(), "{body}");
        if key == "run" {
            assert_eq!(body[key]["status"], "failed");
        }
        if key == "attempts" {
            assert_eq!(body[key][0]["state"], "failed");
        }
        if key == "reconcile" {
            let preview = &body[key];
            assert_eq!(preview["runId"], "run-1");
            assert_eq!(preview["runStatus"], "failed");
            assert_eq!(preview["held"], false);
            assert_eq!(preview["findings"], json!([]));
            assert!(preview["determinations"]
                .as_array()
                .unwrap()
                .iter()
                .all(|entry| entry["accepted"] == false));
        }
        if key == "preview" {
            // Paused: listed once, with no slot the planner would plan.
            assert_eq!(
                body[key]["rows"],
                json!([{"automationId": "inspection", "revision": 1,
                        "disposition": "skipped_not_active"}])
            );
        }
        if key == "explanation" {
            // Paused: no next slot is promised.
            assert_eq!(
                body[key]["conditions"],
                json!([{"code": "not_active", "nextStep": "activate_if_intended"}])
            );
        }
    }
    for (args, error) in [
        (["run", "absent"], "automation run was not found"),
        (["explain", "absent"], "automation routine was not found"),
    ] {
        let missing = Command::new(env!("CARGO_BIN_EXE_coven"))
            .arg("automations")
            .args(args)
            .arg("--json")
            .env("COVEN_HOME", &home)
            .output_serialized()?;
        assert!(!missing.status.success());
        assert!(missing.stdout.is_empty());
        assert_eq!(
            String::from_utf8(missing.stderr)?,
            format!("Error: {error}\n")
        );
    }
    assert_eq!(snapshot()?, before);
    // A retry the daemon refuses says why in fixed words, and leaves the run,
    // its attempts and its occurrence as they were.
    let refused = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "automations",
            "retry",
            "run-1",
            "--prior-attempt",
            "1",
            "--prior-disposition",
            "failed",
            "--json",
        ])
        .env("COVEN_HOME", &home)
        .output_serialized()?;
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert_eq!(
        String::from_utf8(refused.stderr)?,
        "Error: the run is not held for a retry: it is not running\n"
    );
    let held = |rows: Vec<String>| -> Vec<String> {
        rows.into_iter()
            .filter(|row| {
                [
                    "automation_runs:",
                    "automation_attempts:",
                    "automation_occurrences:",
                ]
                .iter()
                .any(|table| row.starts_with(table))
            })
            .collect()
    };
    assert_eq!(held(snapshot()?), held(before.clone()));
    // A fresh request against settled work must be rejected by the daemon,
    // while an identical request after this command succeeds must replay.
    let cancel = |run: &str, reason: &str| {
        Command::new(env!("CARGO_BIN_EXE_coven"))
            .args([
                "automations",
                "cancel",
                run,
                "--expected-state",
                "running",
                "--reason",
                reason,
                "--json",
            ])
            .env("COVEN_HOME", &home)
            .output_serialized()
    };
    let stale = cancel("run-1", "private diagnostic sentinel")?;
    assert!(!stale.status.success());
    assert!(stale.stdout.is_empty());
    let error = String::from_utf8(stale.stderr)?;
    assert!(
        error.contains("already settled") && error.contains("failed"),
        "{error}"
    );
    assert!(!error.contains("cancelled") && !error.contains("sentinel"));
    assert_eq!(held(snapshot()?), held(before));

    // A held running run has a failed attempt and no live session to kill.
    conn.execute_batch("INSERT INTO automation_occurrences
        (id, automation_id, automation_revision, scheduled_for, kind, state, attempt, lease_owner,
         lease_expires_at, created_at, updated_at)
        SELECT 'o-held', id, revision, '2026-10-19T00:00:00Z', 'manual', 'claimed', 1,
            'private diagnostic sentinel', '2099-01-01T00:00:00Z', '2026-10-19T00:00:00Z',
            '2026-10-19T00:00:00Z' FROM automation_definitions WHERE id = 'inspection';
        INSERT INTO automation_runs
        (id, automation_id, automation_revision, occurrence_id, runtime, status, started_at, timeout_at)
        SELECT 'r-held', automation_id, automation_revision, id, 'coven-code', 'running',
            '2026-10-19T00:00:00Z', '2099-01-01T00:00:00Z' FROM automation_occurrences WHERE id = 'o-held';
        INSERT INTO automation_attempts
        (id, run_id, occurrence_id, attempt_number, adoption_key, occurrence_fence_generation,
            dispatch_generation, state, failure_class, retry_classification, not_before, opened_at, settled_at, state_reason)
        VALUES ('a-held', 'r-held', 'o-held', 1, 'held-private-key', 1, 1,
            'failed', 'runtime_error', 'initial', '2026-10-19T00:00:00Z', '2026-10-19T00:00:00Z',
            '2026-10-19T00:00:01Z', 'private diagnostic sentinel');")?;
    let first = cancel("r-held", "private diagnostic sentinel")?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&first.stdout)?,
        json!({
            "schemaVersion":"coven.automations.cancel.v1", "runId":"r-held", "status":"cancelled"
        })
    );
    let replay = cancel("r-held", "private diagnostic sentinel")?;
    assert!(replay.status.success());
    assert_eq!(first.stdout, replay.stdout);
    assert!(first.stderr.is_empty() && replay.stderr.is_empty());
    let changed = cancel("r-held", "different")?;
    assert!(!changed.status.success());
    assert!(String::from_utf8(changed.stderr)?.contains("same reason"));
    let view = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["automations", "run", "r-held", "--json"])
        .env("COVEN_HOME", &home)
        .output_serialized()?;
    assert!(view.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&view.stdout)?["run"]["status"],
        "cancelled"
    );

    let raw: String = conn.query_row(
        "SELECT log_json FROM automation_runs WHERE id = 'run-1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(raw, "private diagnostic sentinel");

    // The weekly slot is several days away, so this disposable daemon cannot
    // dispatch the active fixture during the preview.
    let date = jiff::tz::TimeZone::UTC
        .to_datetime(jiff::Timestamp::now())
        .date()
        .checked_add(jiff::Span::new().days(3))?;
    let weekday =
        ["MO", "TU", "WE", "TH", "FR", "SA", "SU"][date.weekday().to_monday_zero_offset() as usize];
    let created = client.request_json(
        "POST",
        "/api/v1/actions",
        Some(&json!({
            "action": "coven.automations.definition.create.v1", "adoptionKey": "precision-fixture",
            "definition": {"schemaVersion": 1, "id": "precision", "name": "Precision fixture",
                "status": "ACTIVE", "rrule": format!("FREQ=WEEKLY;BYDAY={weekday};BYHOUR=9"), "timezone": "utc",
                "misfire": "latest", "overlap": "forbid", "timeoutMinutes": 30,
                "runtime": "coven-code", "prompt": "private diagnostic sentinel"}
        })),
    )?;
    assert_eq!(created.status, 200);
    let before = snapshot()?;
    let slot = format!("{date}T09:00:00.000Z");
    let after_slot = format!("{date}T09:00:00.000500Z");
    let end = format!("{date}T09:00:00.000500001Z");
    for (start, expected_count) in [(&slot, 1), (&after_slot, 0)] {
        let output = Command::new(env!("CARGO_BIN_EXE_coven"))
            .args([
                "automations",
                "schedule",
                "--automation",
                "precision",
                "--dry-run",
                "--json",
                "--from",
                start,
                "--to",
                &end,
            ])
            .env("COVEN_HOME", &home)
            .output_serialized()?;
        assert!(
            output.status.success(),
            "{start}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout)?;
        let preview = &response["preview"];
        assert_eq!(preview["from"], start.as_str());
        assert_eq!(preview["to"], end);
        let rows = preview["rows"].as_array().unwrap();
        assert_eq!(rows.len(), expected_count);
        if expected_count == 1 {
            assert_eq!(rows[0]["slot"], slot);
            assert_eq!(rows[0]["disposition"], "would_plan");
        }
    }
    assert_eq!(snapshot()?, before);
    Ok(())
}

#[test]
fn inspection_refuses_unavailable_daemon_without_creating_home() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("missing-home");
    for args in [
        vec!["status", "--json"],
        vec!["cancel", "r-held", "--expected-state", "running"],
        vec!["occurrence", "occurrence-1", "--json"],
        vec!["run", "run-1", "--json"],
        vec!["attempts", "run-1", "--json"],
        vec!["reconcile", "run-1", "--dry-run", "--json"],
        vec!["explain", "routine-1", "--json"],
        vec![
            "schedule",
            "--from",
            "2027-01-04T00:00:00Z",
            "--to",
            "2027-01-05T00:00:00Z",
            "--dry-run",
        ],
        vec![
            "retry",
            "run-1",
            "--prior-attempt",
            "1",
            "--prior-disposition",
            "failed",
            "--json",
        ],
        vec![
            "retry",
            "run-1",
            "--prior-attempt",
            "2",
            "--prior-disposition",
            "timed_out",
            "--note",
            "after the outage",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_coven"))
            .arg("automations")
            .args(&args)
            .env("COVEN_HOME", &home)
            .output_serialized()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("owner-local"), "{args:?}: {error}");
        assert!(!error.contains(home.to_str().unwrap()));
        assert!(!home.exists(), "inspection created home: {args:?}");
    }
}

#[test]
fn inspection_help_exposes_reads_without_initializing_state() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("missing-home");
    let output = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["automations", "--help"])
        .env("COVEN_HOME", &home)
        .output_serialized()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for command in [
        "status",
        "occurrence",
        "run",
        "attempts",
        "explain",
        "Preview the slots the planner would consider",
        "Retry a run held after a failure",
        "Cancel a running automation",
        "conformance",
    ] {
        assert!(help.contains(command), "missing {command}");
    }
    assert!(!home.exists());
}

#[test]
fn retry_refuses_bad_arguments_before_reaching_a_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("missing-home");
    let long_note = "n".repeat(501);
    for (args, error) in [
        (
            vec!["--prior-attempt", "0", "--prior-disposition", "failed"],
            "invalid value '0'",
        ),
        (
            vec!["--prior-attempt", "1", "--prior-disposition", "timed-out"],
            "invalid value 'timed-out'",
        ),
        (
            vec!["--prior-attempt", "1", "--prior-disposition", "ambiguous"],
            "invalid value 'ambiguous'",
        ),
        (vec!["--prior-attempt", "1"], "--prior-disposition"),
        (
            vec![
                "--prior-attempt",
                "1",
                "--prior-disposition",
                "failed",
                "--note",
                "",
            ],
            "automation retry arguments are invalid",
        ),
        (
            vec![
                "--prior-attempt",
                "1",
                "--prior-disposition",
                "failed",
                "--note",
                "two\nlines",
            ],
            "automation retry arguments are invalid",
        ),
        (
            vec![
                "--prior-attempt",
                "1",
                "--prior-disposition",
                "failed",
                "--note",
                &long_note,
            ],
            "automation retry arguments are invalid",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_coven"))
            .args(["automations", "retry", "run-1"])
            .args(&args)
            .env("COVEN_HOME", &home)
            .output_serialized()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{args:?}: {stderr}");
        assert!(!stderr.contains("owner-local"), "{args:?}: {stderr}");
        assert!(!home.exists(), "retry created home: {args:?}");
    }
    let spaced = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["automations", "retry", "run 1", "--prior-attempt", "1"])
        .args(["--prior-disposition", "failed"])
        .env("COVEN_HOME", &home)
        .output_serialized()
        .unwrap();
    assert_eq!(
        String::from_utf8(spaced.stderr).unwrap(),
        "Error: automation retry arguments are invalid\n"
    );
    assert!(!home.exists());
}

#[test]
fn schedule_refuses_bad_arguments_before_reaching_a_daemon() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("missing-home");
    let window = [
        "--from",
        "2027-01-04T00:00:00Z",
        "--to",
        "2027-01-05T00:00:00Z",
    ];
    for (args, error) in [
        // No form of the command changes the schedule, so it must be asked
        // for as a dry run.
        (window.to_vec(), "--dry-run"),
        (
            vec![
                "--from",
                "monday",
                "--to",
                "2027-01-05T00:00:00Z",
                "--dry-run",
            ],
            "RFC 3339",
        ),
        (
            [window.as_slice(), &["--limit", "0", "--dry-run"]].concat(),
            "invalid value '0'",
        ),
        (
            [window.as_slice(), &["--limit", "501", "--dry-run"]].concat(),
            "invalid value '501'",
        ),
        (
            vec![
                "--from",
                "2027-01-04T00:00:00Z",
                "--to",
                "2027-01-20T00:00:00Z",
                "--dry-run",
            ],
            "at most 15 days",
        ),
        (
            vec![
                "--from",
                "2027-01-05T00:00:00Z",
                "--to",
                "2027-01-04T00:00:00Z",
                "--dry-run",
            ],
            "`to` must be after `from`",
        ),
        (
            [
                window.as_slice(),
                &["--observed-at", "2020-01-01T00:00:00Z", "--dry-run"],
            ]
            .concat(),
            "`observedAt` may not be earlier",
        ),
        (
            [
                window.as_slice(),
                &["--automation", "two\nlines", "--dry-run"],
            ]
            .concat(),
            "`id` is not a valid automation id",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_coven"))
            .args(["automations", "schedule"])
            .args(&args)
            .env("COVEN_HOME", &home)
            .output_serialized()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains(error), "{args:?}: {stderr}");
        assert!(!stderr.contains("owner-local"), "{args:?}: {stderr}");
        assert!(!home.exists(), "schedule created home: {args:?}");
    }
}

#[test]
fn cancel_validates_the_run_confirmation_and_reason_before_ipc() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("missing-home");
    let reason = "é".repeat(501);
    let command = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_coven"))
            .args(["automations", "cancel"])
            .args(args)
            .env("COVEN_HOME", &home)
            .output_serialized()
            .unwrap()
    };
    for args in [
        vec!["run-1"],
        vec!["run-1", "--expected-state", "failed"],
        vec!["bad run", "--expected-state", "running"],
        vec!["run-1", "--expected-state", "running", "--reason", &reason],
    ] {
        let output = command(&args);
        assert_eq!(output.status.code(), Some(2));
        assert!(!String::from_utf8(output.stderr)
            .unwrap()
            .contains("owner-local daemon unavailable"));
    }
    let valid = command(&[
        "run-1",
        "--expected-state",
        "running",
        "--reason",
        &"é".repeat(500),
    ]);
    assert_eq!(valid.status.code(), Some(1));
    assert!(String::from_utf8(valid.stderr)
        .unwrap()
        .contains("owner-local"));
    assert!(!home.exists());
}
