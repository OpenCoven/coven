#![cfg(any(unix, windows))]
//! `coven automations events` against a disposable daemon and against none.
use anyhow::{bail, Context, Result};
use coven_client::{DaemonClient, DaemonEndpoint};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const PROMPT: &str = "private-prompt-marker";

struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cli(root: &Path, home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
    #[cfg(unix)]
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
        .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
        .env("HOME", root)
        .env("COVEN_HOME", home)
        .stdin(Stdio::null());
    command
}

fn events(root: &Path, home: &Path, args: &[&str]) -> Result<Output> {
    Ok(cli(root, home)
        .args(["automations", "events"])
        .args(args)
        .output()?)
}

fn page(root: &Path, home: &Path, args: &[&str]) -> Result<Value> {
    let output = events(root, home, args)?;
    assert!(output.status.success(), "event read {args:?} failed");
    assert!(output.stderr.is_empty());
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn ids(page: &Value) -> Result<Vec<String>> {
    page["events"]
        .as_array()
        .context("events")?
        .iter()
        .map(|event| Ok(event["eventId"].as_str().context("eventId")?.to_owned()))
        .collect()
}

/// The tables a read must leave alone. The daemon's event read records a
/// checkpoint, so its checkpoint ledger is the one table left out.
fn snapshot(conn: &Connection) -> Result<Vec<Vec<String>>> {
    let mut all = Vec::new();
    for table in [
        "automation_definitions",
        "automation_occurrences",
        "automation_runs",
        "automation_attempts",
        "automation_command_adoptions",
        "automation_command_reservations",
        "automation_events",
        "automation_event_stream_heads",
    ] {
        let mut statement = conn.prepare(&format!("SELECT * FROM {table} ORDER BY 1"))?;
        let columns = statement.column_count();
        all.push(
            statement
                .query_map([], |row| {
                    let mut values = Vec::new();
                    for column in 0..columns {
                        values.push(format!("{:?}", row.get_ref(column)?));
                    }
                    Ok(values.join("|"))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        );
    }
    Ok(all)
}

#[test]
fn events_missing_daemon_never_creates_home() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("must-not-be-created");
    let output = events(root.path(), &home, &["--json"])?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("owner-local Coven daemon unavailable")
    );
    assert!(
        !home.exists(),
        "the read created a store or started a daemon"
    );
    Ok(())
}

#[test]
fn real_daemon_event_pages_join_and_stay_minimized() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path().join("home");
    let reservation = TcpListener::bind("127.0.0.1:0")?;
    let address = reservation.local_addr()?;
    drop(reservation);
    let mut daemon = Daemon(
        cli(root.path(), &home)
            .args(["daemon", "serve", "--tcp", &address.to_string()])
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(root.path().join("daemon.log"))?)
            .spawn()?,
    );
    // Generous hang guard; readiness is established by authenticated health.
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(endpoint) = DaemonEndpoint::discover(&home) {
            if DaemonClient::new(endpoint).health().is_ok() {
                break;
            }
        }
        if daemon.0.try_wait()?.is_some() || Instant::now() >= deadline {
            bail!("isolated events daemon did not become ready");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let empty = page(root.path(), &home, &["--json"])?;
    assert_eq!(empty["events"], json!([]));
    for extra in [vec![], vec!["--json"]] {
        let mut args = vec!["--stream", "run", "--id", "private-unknown-run"];
        args.extend(extra);
        let output = events(root.path(), &home, &args)?;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr)?.trim(),
            "Error: automation event stream not found"
        );
    }
    // Paused routines: each commits one event and gives the scheduler nothing
    // to plan, so the feed holds still while it is read.
    for id in ["routine-a", "routine-b", "routine-c"] {
        let response = DaemonClient::new(DaemonEndpoint::discover(&home)?).request_json(
            "POST",
            "/api/v1/actions",
            Some(&json!({
                "action": "coven.automations.definition.create.v1",
                "adoptionKey": format!("adopt:create:{id}:0001"),
                "definition": {
                    "schemaVersion": 1, "id": id, "name": "Events view", "status": "PAUSED",
                    "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
                    "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
                    "prompt": PROMPT
                },
            })),
        )?;
        assert_eq!(response.status, 200);
    }
    let conn = Connection::open(home.join("coven.sqlite3"))?;
    conn.busy_timeout(Duration::from_secs(10))?;
    let before = snapshot(&conn)?;

    let whole = page(root.path(), &home, &["--json"])?;
    assert_eq!(whole["schemaVersion"], "coven.automations.events.v1");
    assert_eq!(whole["stream"], json!({"kind": "feed", "id": "all"}));
    let all = ids(&whole)?;
    assert_eq!(all.len(), 3);

    // Two pages, the second from the first's cursor: no gap and no repeat.
    let first = page(root.path(), &home, &["--json", "--limit", "2"])?;
    assert_eq!(first["pageFull"], true);
    let cursor = first["nextAfter"].as_u64().context("next cursor")?;
    let second = page(
        root.path(),
        &home,
        &["--json", "--limit", "2", "--after", &cursor.to_string()],
    )?;
    assert_eq!(second["after"], cursor);
    assert_eq!(second["pageFull"], false);
    let mut joined = ids(&first)?;
    joined.extend(ids(&second)?);
    assert_eq!(joined, all);

    let stream = page(
        root.path(),
        &home,
        &["--json", "--stream", "automation", "--id", "routine-b"],
    )?;
    assert_eq!(ids(&stream)?, [all[1].clone()]);
    assert_eq!(stream["events"][0]["kind"], "definition.created");
    assert_eq!(stream["events"][0]["automationId"], "routine-b");

    let human = events(root.path(), &home, &["--limit", "2"])?;
    assert!(human.status.success());
    let human = String::from_utf8(human.stdout)?;
    assert!(human.ends_with(&format!(
        "Next page: --after {cursor} (this page is full; more events may follow)\n"
    )));

    // The stored event carries the routine's prompt digest and an adoption
    // key; the routine itself carries the prompt. None of it is shown.
    for output in [&whole.to_string(), &stream.to_string(), &human] {
        for private in [
            PROMPT,
            "adopt:",
            "adoptionKey",
            "payload",
            "producer",
            "ecp",
        ] {
            assert!(!output.contains(private), "output shows `{private}`");
        }
    }

    let after = snapshot(&conn)?;
    for (index, (before, after)) in before.iter().zip(&after).enumerate() {
        assert!(
            before == after,
            "event reads changed table {index}: {} before rows, {} after rows",
            before.len(),
            after.len()
        );
    }
    Ok(())
}
