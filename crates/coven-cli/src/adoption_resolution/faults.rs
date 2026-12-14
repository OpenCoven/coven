//! Fault selection exists only in the CLI test executable. This uses the same
//! owner socket, runtime, writer and storage as a normal daemon.
#[path = "../../tests/support/o4_daemon.rs"]
mod ipc;

use anyhow::{ensure, Result};
use ipc::{call, proof, query, Home};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::OnceLock,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FaultBoundary {
    BeforeAdoptionCommit,
    AfterAdoptionCommitBeforeRuntime,
    DuringInputDelivery,
    BeforeFenceCommit,
    AfterFenceCommitBeforeReply,
}
use FaultBoundary::*;

static STOP: OnceLock<(PathBuf, String)> = OnceLock::new();
pub(crate) fn pause(point: FaultBoundary) {
    let Some((home, selected)) = STOP.get() else {
        return;
    };
    if selected != &format!("{point:?}") || home.join("ready").exists() {
        return;
    }
    fs::write(home.join("ready"), b"ready").unwrap();
    let start = Instant::now();
    while !home.join("release").exists() {
        // A hang guard only. Release or process death selects the outcome.
        assert!(
            start.elapsed() < Duration::from_secs(180),
            "release missing after {:?}",
            start.elapsed()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[ignore = "isolated O4 daemon subprocess launched by the fault matrix"]
fn fault_worker() -> Result<()> {
    let home = PathBuf::from(std::env::var_os("COVEN_HOME").unwrap());
    let selected = fs::read_to_string(home.join("boundary"))?;
    STOP.set((home.clone(), selected)).unwrap();
    crate::daemon::serve_forever(&home, crate::current_timestamp(), None, &[])
}

fn worker() -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args([
        "--ignored",
        "--exact",
        "adoption_resolution::faults::fault_worker",
        "--nocapture",
    ]);
    Ok(command)
}

#[derive(Debug)]
struct FaultReceipt {
    boundary: FaultBoundary,
    killed: bool,
    authority: String,
    disposition: Value,
    counts: [i64; 4],
    launches: usize,
}

fn run_o4_fault_case(point: FaultBoundary, kill: bool) -> Result<FaultReceipt> {
    let home = Home::new()?;
    let dir = home.path();
    fs::write(dir.join("boundary"), format!("{point:?}"))?;
    let mut server = home.start(worker()?)?;
    let authority = server.id.clone();
    let mut request = proof(&authority, "root");
    let fence = matches!(point, BeforeFenceCommit | AfterFenceCommitBeforeReply);
    let input = point == DuringInputDelivery;
    let before = matches!(point, BeforeAdoptionCommit | BeforeFenceCommit);
    let (route, body) = if input {
        let session = server.post("adopted-sessions", &home.launch(&request), 201)?;
        server.until("live harness", || {
            Ok((home.signals("invoked") == 1).then_some(()))
        })?;
        let id = session["id"].as_str().unwrap();
        request["operation"] = json!("input");
        request["sessionId"] = json!(id);
        request["requestAdoption"]["key"] = json!("input:one");
        (
            format!("sessions/{id}/adopted-input"),
            json!({"data":"synthetic\n","expectedAuthorityId":authority,"executionBinding":request["executionBinding"],"requestAdoption":request["requestAdoption"]}),
        )
    } else if fence {
        ("return-or-fence".into(), request.clone())
    } else {
        ("adopted-sessions".into(), home.launch(&request))
    };
    let expected = if fence {
        "proven-not-adopted"
    } else {
        "adopted"
    };
    let socket_home = dir.to_owned();
    let sender = std::thread::spawn(move || call(&socket_home, &route, Some(&body)));
    let ready = server.until("selected transaction boundary", || {
        if dir.join("ready").exists() {
            return Ok(Some(()));
        }
        ensure!(
            !sender.is_finished(),
            "{point:?} returned before selected boundary"
        );
        Ok(None)
    });
    if let Err(error) = ready {
        drop(server);
        anyhow::bail!("{error}; sender: {:?}", sender.join());
    }
    // The open transaction is invisible to an independent snapshot. After
    // commit, return-or-fence must observe adoption even with delivery stalled.
    let observed = server.post(
        if before { "lookup" } else { "return-or-fence" },
        &request,
        200,
    )?;
    assert_eq!(
        observed["data"]["disposition"],
        if before { "unknown" } else { expected }
    );
    if input {
        server.until("input reached fixture", || {
            Ok((home.signals("read") == 1).then_some(()))
        })?;
        assert_eq!(home.counts()?, [1, 2, 0, 0]);
    } else {
        assert_eq!(home.signals("invoked"), 0);
    }
    if kill {
        server.child.kill()?;
        server.child.wait()?;
        ensure!(sender.join().unwrap().is_err(), "reply escaped before kill");
    } else {
        fs::write(dir.join("release"), b"go")?;
        let (status, _) = sender.join().unwrap()?;
        assert_eq!(
            status,
            if fence {
                200
            } else if input {
                202
            } else {
                201
            }
        );
        if !fence {
            server.until("runtime invocation", || {
                Ok((home.signals("invoked") == 1).then_some(()))
            })?;
        }
    }
    drop(server);
    fs::write(dir.join("boundary"), "reopen")?;
    let reopened = home.start(worker()?)?;
    assert_eq!(reopened.id, authority);
    let data = reopened.post("lookup", &request, 200)?["data"].clone();
    let missing = before && kill;
    assert_eq!(
        data["disposition"],
        if missing { "unknown" } else { expected }
    );
    if !missing {
        let replay = reopened.post("return-or-fence", &request, 200)?;
        assert_eq!(replay["data"]["disposition"], data["disposition"]);
        if fence {
            assert_eq!(replay["data"]["fence"], data["fence"])
        } else {
            assert_eq!(replay["data"]["adoption"]["delivery"], "not_asserted")
        }
    }
    let page = reopened.post("query", &query(&request, None), 200)?;
    assert_eq!(
        page["data"]["items"].as_array().unwrap().len(),
        usize::from(!missing)
    );
    Ok(FaultReceipt {
        boundary: point,
        killed: kill,
        authority,
        disposition: data["disposition"].clone(),
        counts: home.counts()?,
        launches: home.signals("invoked"),
    })
}

#[test]
fn kill_and_stall_at_o4_commit_and_delivery_boundaries() -> Result<()> {
    for point in [
        BeforeAdoptionCommit,
        AfterAdoptionCommitBeforeRuntime,
        DuringInputDelivery,
        BeforeFenceCommit,
        AfterFenceCommitBeforeReply,
    ] {
        for kill in [true, false] {
            let receipt = run_o4_fault_case(point, kill)?;
            eprintln!("{receipt:?}");
            assert_eq!((receipt.boundary, receipt.killed), (point, kill));
            assert!(uuid::Uuid::parse_str(&receipt.authority).is_ok());
            let expected = match point {
                BeforeAdoptionCommit | BeforeFenceCommit if kill => ([0, 0, 0, 0], 0, "unknown"),
                BeforeFenceCommit | AfterFenceCommitBeforeReply => {
                    ([0, 0, 1, 0], 0, "proven-not-adopted")
                }
                DuringInputDelivery => ([1, 2, 0, i64::from(!kill)], 1, "adopted"),
                _ => ([1, 1, 0, 0], usize::from(!kill), "adopted"),
            };
            assert_eq!(
                (
                    receipt.counts,
                    receipt.launches,
                    receipt.disposition.as_str().unwrap()
                ),
                expected
            );
        }
    }
    Ok(())
}
