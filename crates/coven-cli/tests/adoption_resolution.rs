//! Uninstrumented binary on owner-local IPC. Exact stop points run in the
//! CLI test binary so the shipped daemon has no fault commands or switches.
#![cfg(unix)]
#[path = "support/o4_daemon.rs"]
mod ipc;
use anyhow::Result;
use ipc::{proof, query, Home};
use serde_json::{json, Value};
use std::{fs, io::Write, process::Command};
fn daemon() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_coven"));
    cmd.args(["daemon", "serve"]);
    cmd
}

#[test]
fn pinned_calls_cannot_cross_authorities_even_if_the_reply_is_lost() -> Result<()> {
    let a = Home::new()?;
    let b = Home::new()?;
    let first = a.start(daemon())?;
    let mut pin = fs::File::create(a.path().join("pin"))?;
    pin.write_all(first.id.as_bytes())?;
    pin.sync_all()?;
    fs::File::open(a.path())?.sync_all()?;
    let mut input_proof = proof(&first.id, "existing");
    let existing = first.post("adopted-sessions", &a.launch(&input_proof), 201)?;
    let session = existing["id"].as_str().unwrap();
    input_proof["operation"] = json!("input");
    input_proof["sessionId"] = json!(session);
    input_proof["requestAdoption"]["key"] = json!("synthetic-input");
    drop(first);
    let saved = fs::read_to_string(a.path().join("pin"))?;
    let request = proof(&saved, "root");
    let replacement = b.start(daemon())?;
    assert_ne!(replacement.id, saved);
    let input = json!({"expectedAuthorityId":saved,"data":"fixture","executionBinding":input_proof["executionBinding"],"requestAdoption":input_proof["requestAdoption"]});
    for (route, body) in [
        ("adopted-sessions".to_owned(), b.launch(&request)),
        (format!("sessions/{session}/adopted-input"), input),
    ] {
        // A transport that loses the reply after the write. Drain bytes into a
        // sink to establish daemon completion without decoding any result.
        let mut lost = ipc::submit(b.path(), &route, Some(&body))?;
        assert!(std::io::copy(&mut lost, &mut std::io::sink())? > 0);
        assert_eq!(b.counts()?, [0; 4]);
        // Separate positive observation of the refusal, using the same pin.
        let denial = replacement.post(&route, &body, 409)?;
        assert_eq!(
            denial["error"]["code"],
            "adoption_resolution_authority_lost"
        );
    }
    drop(replacement);
    assert_eq!(b.counts()?, [0; 4]);
    assert_eq!(b.signals("invoked"), 0);
    let recovered = a.start(daemon())?;
    assert_eq!(recovered.id, saved);
    assert_eq!(
        recovered.post("lookup", &request, 200)?["data"]["disposition"],
        "unknown"
    );
    assert_eq!(
        recovered.post("lookup", &input_proof, 200)?["data"]["disposition"],
        "unknown"
    );
    let mut unpinned = request.clone();
    unpinned
        .as_object_mut()
        .unwrap()
        .remove("expectedAuthorityId");
    assert_eq!(
        recovered.post("return-or-fence", &unpinned, 400)?["error"]["code"],
        "adoption_resolution_invalid"
    );
    assert_eq!(a.counts()?, [1, 1, 0, 0]);
    Ok(())
}

#[test]
fn discovery_after_restart_preserves_children_and_fences() -> Result<()> {
    let home = Home::new()?;
    let mut first = home.start(daemon())?;
    let root = proof(&first.id, "root");
    let session = first.post("adopted-sessions", &home.launch(&root), 201)?;
    let parent = session["id"].as_str().unwrap();
    for key in ["child-1", "child-2"] {
        let mut child = proof(&first.id, key);
        child["executionBinding"]["parent"] =
            json!({"sessionId":parent,"graphId":"graph","nodeId":"root","attemptId":"attempt"});
        child["executionBinding"]["delegationDigest"] = json!(format!("sha256:{}", "d".repeat(64)));
        first.post("adopted-sessions", &home.launch(&child), 201)?;
    }
    first.until("three launches", || {
        Ok((home.signals("invoked") == 3).then_some(()))
    })?;
    let excluded = proof(&first.id, "blocked");
    let receipt = first.post("return-or-fence", &excluded, 200)?;
    let mut scan = query(&root, None);
    scan["cursor"] = first.post("query", &scan, 200)?["data"]["nextCursor"].clone();
    assert!(scan["cursor"].is_string());
    drop(first);
    let second = home.start(daemon())?;
    assert_eq!(second.post("return-or-fence", &excluded, 200)?, receipt);
    assert_eq!(
        second.post("adopted-sessions", &home.launch(&excluded), 409)?["error"]["code"],
        "request_adoption_fenced"
    );
    for (scope, keys) in [
        (None, vec!["root", "child-1", "child-2", "blocked"]),
        (Some(parent), vec!["child-1", "child-2"]),
    ] {
        let mut body = query(&root, scope);
        for key in keys {
            let response = second.post("query", &body, 200)?;
            let page = &response["data"];
            assert_eq!(page["authorityId"], second.id);
            assert_eq!(page["items"].as_array().unwrap().len(), 1);
            let item = &page["items"][0];
            assert_eq!(item["requestAdoption"]["key"], key);
            assert_eq!(
                item["disposition"],
                if key == "blocked" {
                    "proven-not-adopted"
                } else {
                    "adopted"
                }
            );
            body["cursor"] = page["nextCursor"].clone();
        }
        assert_eq!(body["cursor"], Value::Null);
    }
    let continuation = second.post("query", &scan, 200)?;
    assert_eq!(
        continuation["data"]["items"][0]["requestAdoption"]["key"],
        "child-1"
    );
    scan["selector"]["graphId"] = json!("changed");
    assert_eq!(
        second.post("query", &scan, 400)?["error"]["code"],
        "adoption_resolution_invalid"
    );
    assert_eq!(home.counts()?, [3, 3, 1, 0]);
    assert_eq!(home.signals("invoked"), 3);
    Ok(())
}

#[test]
fn historical_reservation_and_quarantined_copy_remain_unsettled() -> Result<()> {
    let home = Home::new()?;
    let mut live = home.start(daemon())?;
    let root = proof(&live.id, "root");
    live.post("adopted-sessions", &home.launch(&root), 201)?;
    live.until(
        "launch",
        || Ok((home.signals("invoked") == 1).then_some(())),
    )?;
    drop(live);

    // Synthesize a bound row that predates the request key in an otherwise
    // continuous fixture. Let the real startup migration reserve it.
    let db = home.path().join("coven.sqlite3");
    let conn = rusqlite::Connection::open(&db)?;
    let stored: String =
        conn.query_row("SELECT execution_binding_json FROM sessions", [], |r| {
            r.get(0)
        })?;
    let historical = stored.replace("\"root\"", "\"historical\"");
    assert_ne!(stored, historical);
    conn.execute(
        "INSERT INTO sessions (id,project_root,harness,title,status,created_at,updated_at,execution_binding_json)
         VALUES (?1,'/synthetic','codex','synthetic','completed',?2,?2,?3)",
        rusqlite::params![uuid::Uuid::new_v4().to_string(),"2026-11-03T00:00:00Z",historical],
    )?;
    drop(conn);
    let reopened = home.start(daemon())?;
    let mut scan = query(&root, None);
    scan["cursor"] = reopened.post("query", &scan, 200)?["data"]["nextCursor"].clone();
    let last = reopened.post("query", &scan, 200)?;
    let item = &last["data"]["items"][0];
    assert_eq!(item["executionBinding"]["nodeId"], "historical");
    assert_eq!(item["disposition"], "unknown");
    assert!(
        item["requestAdoption"].is_null() && item["adoption"].is_null() && item["fence"].is_null()
    );
    assert_eq!(
        reopened.post("return-or-fence", &proof(&reopened.id, "historical"), 409)?["error"]["code"],
        "adoption_resolution_unknown"
    );
    drop(reopened);

    // Copy only after the process exits and the WAL has been checkpointed.
    let copy = Home::new()?;
    let conn = rusqlite::Connection::open(&db)?;
    assert_eq!(
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r
            .get::<_, i64>(0))?,
        0
    );
    drop(conn);
    fs::copy(db, copy.path().join("coven.sqlite3"))?;
    fs::write(
        copy.path().join("adoption-resolution.quarantine"),
        b"restore",
    )?;
    let blocked = copy.start(daemon())?;
    assert!(blocked.id.is_empty());
    for route in ["lookup", "return-or-fence", "query"] {
        let body = if route == "query" { &scan } else { &root };
        assert_eq!(
            blocked.post(route, body, 409)?["error"]["code"],
            "adoption_resolution_authority_lost"
        );
    }
    assert_eq!(copy.counts()?, [2, 2, 0, 0]);
    assert_eq!(copy.signals("invoked"), 0);
    Ok(())
}
