//! Disposable scoped read crash fixtures (#1608): a daemon worker is killed
//! while its attempt reads under `r0-read.2`, or while that attempt's run ends
//! and settles. The parent then starts the daemon's recovery over the same
//! store. A run settles as a success only if its channel's close and its signed
//! terminal evidence both committed before the crash; otherwise it is held,
//! with no receipt, and nothing is read or launched again.
//!
//! The harness is the stand-in of [`super::scoped_read_fixture`]; no harness
//! process starts.
use crate::timestamp::UtcTime;
use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::command_process_crash_recovery::{
    abruptly_terminated, announce, spawn_worker, SCRATCH_ENV,
};
use super::process_crash_fixture::{
    install_pause, open_raw, park, raw_integrity_ok, worker_home, write_transaction_open, Pause,
};
use super::run_launch_process_crash::{pass, restart, snapshot_tables, CountingRuntime, REFUSED};
use super::scoped_read_fixture::{
    claimed, commitments, dispatch, end_session, failed, present, rows, settled, Call, Folder,
    Grant, Harness, Layout, Preflight, Settled, StandIn, Tool, Transcript, Where, FAILED,
};
use super::{scoped_read_tempdir, valid_case_id};
use crate::automations::runner::settle_finished_runs;
use crate::automations::scoped_read::channel;

const INVALID: &str = "conformance vector is invalid";
const SCHEMA: &str = "coven.automations.scoped-read-process-crash-recovery-vectors.v1";
const WORKER: &str = "scoped-read-crash-worker";
/// Short, because a channel's socket path beneath it has to fit in about 100
/// bytes.
const HOME_PREFIX: &str = "w";
/// How long a worker has to set up its home, launch, read and reach its
/// boundary. A fixture hang guard, not a claim about recovery speed.
const WORKER_GUARD: Duration = Duration::from_secs(30);
/// Past the run's 30 minutes, when the daemon's pass enforces its deadline.
const AFTER_DEADLINE: jiff::SignedDuration = jiff::SignedDuration::from_mins(31);
const REPLAY: jiff::SignedDuration = jiff::SignedDuration::from_mins(32);

const GRANT: Grant = Grant {
    folder: Folder::Project,
    root: "project",
    scopes: &[("notes/today.md", false)],
};
const READ: Call = Call {
    tool: Tool::Read,
    path: Where::Relative("notes/today.md"),
};

/// Where the worker stops, in order, and the uninterrupted control.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Boundary {
    /// One read is served. A second has been asked for and cannot commit,
    /// because the worker holds the store's write lock.
    ReadInFlight,
    /// Both reads are committed and answered. The channel is open.
    AfterReads,
    /// The channel's close committed. The session has not ended.
    AfterClose,
    /// Inside the transaction that ends the session, after its signed
    /// evidence is written.
    InsideSessionEnd,
    AfterSessionEnd,
    /// Inside the settlement's transaction, after the receipt is written.
    InsideSettlement,
    AfterSettlement,
    None,
}

impl Boundary {
    const ALL: [Self; 8] = [
        Self::ReadInFlight,
        Self::AfterReads,
        Self::AfterClose,
        Self::InsideSessionEnd,
        Self::AfterSessionEnd,
        Self::InsideSettlement,
        Self::AfterSettlement,
        Self::None,
    ];

    /// The worker holds the store's write lock when it stops.
    fn holds_the_store(self) -> bool {
        matches!(
            self,
            Self::ReadInFlight | Self::InsideSessionEnd | Self::InsideSettlement
        )
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Case {
    case_id: String,
    boundary: Boundary,
    expected: Expected,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Expected {
    terminated: bool,
    /// What the crash left: the gate's rows, recorded closes, and channel
    /// folders, each of which holds a token.
    commitments: Vec<String>,
    closes: u64,
    channel_folders: u64,
    after_exit: State,
    after_restart: State,
    /// After a pass past the run's deadline.
    after_deadline: State,
    channel_folders_after_restart: u64,
    /// No restart or pass may add a commitment, a close or a decision.
    reads_replayed: bool,
    decisions: u64,
    stops: u64,
    launches: u64,
    integrity_ok: bool,
    replay_is_noop: bool,
}

#[derive(Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct State {
    run: String,
    occurrence: String,
    reason: Option<String>,
    receipt: String,
}

impl From<Settled> for State {
    fn from(settled: Settled) -> Self {
        Self {
            run: settled.run,
            occurrence: settled.occurrence,
            reason: settled.reason,
            receipt: settled.receipt,
        }
    }
}

/// Hidden worker: its input cannot choose a store. Every invocation creates a
/// fresh random folder under the caller's conformance scratch root, which the
/// parent owns and removes after killing and reaping this worker.
pub(super) fn worker(input: &Value) -> Result<(), &'static str> {
    let case: Case = serde_json::from_value(input.clone()).map_err(|_| INVALID)?;
    if !valid_case_id(&case.case_id) {
        return Err(INVALID);
    }
    let boundary = case.boundary;
    let scratch = std::env::var_os(SCRATCH_ENV).ok_or(FAILED)?;
    let root = tempfile::Builder::new()
        .prefix(HOME_PREFIX)
        .rand_bytes(3)
        .tempdir_in(scratch)
        .map_err(failed)?
        // A killed process cannot run TempDir::drop; the parent removes it.
        .keep();
    let relative_home = root
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(FAILED)?
        .to_owned();
    let paused = json!({"state":"paused", "boundary":boundary, "relativeHome":relative_home});
    let layout = Layout::at(&root);
    let mut conn = claimed(&layout, &GRANT)?;
    let runtime = StandIn::new(&layout, &GRANT, Preflight::Scoped, None);
    dispatch(&conn, &runtime)?;
    let opened = runtime.opened.borrow_mut().take().ok_or(FAILED)?;
    let mut harness = Harness::connect(&opened.channel)?;
    served(harness.call(&layout, READ)?)?;

    if boundary == Boundary::ReadInFlight {
        let _held =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(failed)?;
        harness.request(&layout, READ)?;
        park(&paused);
    }
    served(harness.call(&layout, READ)?)?;
    if boundary == Boundary::AfterReads {
        park(&paused);
    }
    drop(harness);
    opened.channel.close();
    if boundary == Boundary::AfterClose {
        park(&paused);
    }
    let mut transcript = Transcript::open(None);
    transcript.call(Tool::Read, true);
    transcript.call(Tool::Read, true);
    transcript.finish();
    let pause = match boundary {
        Boundary::InsideSessionEnd => Some("main.automation_runtime_terminal_evidence"),
        Boundary::InsideSettlement => Some("main.automation_receipts"),
        _ => None,
    };
    if let Some(table) = pause {
        crate::automations::runtime_terminal_evidence::ensure_runtime_terminal_evidence_schema(
            &conn,
        )
        .map_err(failed)?;
        let trigger = format!("AFTER INSERT ON {table}");
        install_pause(&mut conn, Pause::After(&trigger), paused.clone())?;
    }
    end_session(&conn, &opened.session_id, &transcript)?;
    if boundary == Boundary::AfterSessionEnd {
        park(&paused);
    }
    settle_finished_runs(&conn, present()?).map_err(failed)?;
    if boundary == Boundary::AfterSettlement {
        park(&paused);
    }
    if boundary != Boundary::None {
        return Err(FAILED);
    }
    drop(conn);
    announce(&json!({"state":"settled", "boundary":boundary, "relativeHome":relative_home}))
}

fn served(reply: String) -> Result<(), &'static str> {
    (reply == "served").then_some(()).ok_or(FAILED)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct VectorSet {
    schema_version: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Handshake {
    state: String,
    boundary: Boundary,
    relative_home: String,
}

pub(super) fn evaluate(vector: &Value) -> Result<(bool, Vec<Value>), &'static str> {
    let vectors: VectorSet = serde_json::from_value(vector.clone()).map_err(|_| INVALID)?;
    // Every boundary, once each.
    if vectors.schema_version != SCHEMA || vectors.cases.len() != Boundary::ALL.len() {
        return Err(INVALID);
    }
    let mut ids = BTreeSet::new();
    let mut boundaries = BTreeSet::new();
    for case in &vectors.cases {
        if !valid_case_id(&case.case_id)
            || !ids.insert(&case.case_id)
            || !boundaries.insert(case.boundary)
        {
            return Err(INVALID);
        }
    }
    let mut passed = true;
    let mut observations = Vec::with_capacity(vectors.cases.len());
    for case in &vectors.cases {
        let (pause_consistent, observed) = observe(case)?;
        let matches = pause_consistent && observed == case.expected;
        passed &= matches;
        observations.push(json!({
            "caseId": case.case_id,
            "boundary": case.boundary,
            "matches": matches,
            "pauseConsistent": pause_consistent,
            "observed": observed,
        }));
    }
    Ok((passed, observations))
}

/// Everything a restart or a later pass could change.
fn snapshot(conn: &Connection) -> Result<Vec<Vec<rusqlite::types::Value>>, &'static str> {
    snapshot_tables(
        conn,
        &[
            "automation_occurrences",
            "automation_runs",
            "automation_attempts",
            "automation_events",
            "sessions",
            "automation_scoped_read_commitments",
            "automation_scoped_read_closes",
            "automation_threads_decisions",
        ],
    )
}

/// The rows a replayed read or a second launch would add to.
fn reads(conn: &Connection) -> Result<(Vec<String>, u64, u64), &'static str> {
    Ok((
        commitments(conn)?,
        rows(conn, "automation_scoped_read_closes")?,
        rows(conn, "automation_threads_decisions")?,
    ))
}

fn channel_folders(home: &Path) -> Result<u64, &'static str> {
    let entries = std::fs::read_dir(channel::runtime_dir(home)).map_err(failed)?;
    u64::try_from(entries.count()).map_err(failed)
}

fn observe(case: &Case) -> Result<(bool, Expected), &'static str> {
    let root = scoped_read_tempdir()?;
    crate::daemon::ensure_private_coven_home(root.path()).map_err(failed)?;
    let payload = serde_json::to_vec(case).map_err(|_| INVALID)?;
    let (mut process, receiver) = spawn_worker::<Handshake>(WORKER, payload, root.path())?;
    let ready = receiver.recv_timeout(WORKER_GUARD).map_err(failed)??;
    let crash = case.boundary != Boundary::None;
    if ready.boundary != case.boundary || ready.state != if crash { "paused" } else { "settled" } {
        return Err(FAILED);
    }
    let layout = Layout::at(&worker_home(
        root.path(),
        &ready.relative_home,
        HOME_PREFIX,
    )?);
    let path = crate::api::store_path(&layout.home);
    let pause_consistent = if crash {
        write_transaction_open(&open_raw(&path)?)? == case.boundary.holds_the_store()
    } else {
        true
    };
    let status = process.finish(crash)?;
    let terminated = abruptly_terminated(&status);
    if crash != terminated || (!crash && !status.success()) {
        return Err(FAILED);
    }
    drop(process);
    let integrity_ok = raw_integrity_ok(&path)?;

    let conn = layout.store()?;
    let left = reads(&conn)?;
    let after_exit = settled(&layout, &conn)?.into();
    let channel_folders_left = channel_folders(&layout.home)?;
    drop(conn);

    // The daemon's startup over the store the worker left, then its passes.
    let started: UtcTime = present()?;
    let runtime = CountingRuntime::default();
    crate::daemon::recover_stale_scoped_read_channels(&layout.home);
    let leadership = restart(&layout.home, &runtime, started)?;
    let after_restart = settled(&layout, &layout.store()?)?.into();
    let channel_folders_after_restart = channel_folders(&layout.home)?;
    pass(
        &layout.home,
        &runtime,
        &leadership,
        started + AFTER_DEADLINE,
        "deadline",
    )?;
    let conn = layout.store()?;
    let after_deadline = settled(&layout, &conn)?.into();
    let before_replay = snapshot(&conn)?;
    let (stops, launches) = (runtime.stops(), runtime.launches());
    drop(conn);
    // A further pass must change nothing.
    match pass(
        &layout.home,
        &runtime,
        &leadership,
        started + REPLAY,
        "deadline",
    ) {
        Err(error) if error != REFUSED => return Err(error),
        _ => {}
    }
    let conn = layout.store()?;
    let replay_is_noop = snapshot(&conn)? == before_replay
        && (runtime.stops(), runtime.launches()) == (stops, launches);
    let reads_replayed = reads(&conn)? != left;
    let (commitments, closes, decisions) = left;
    Ok((
        pause_consistent,
        Expected {
            terminated,
            commitments,
            closes,
            channel_folders: channel_folders_left,
            after_exit,
            after_restart,
            after_deadline,
            channel_folders_after_restart,
            reads_replayed,
            decisions,
            stops,
            launches,
            integrity_ok,
            replay_is_noop,
        },
    ))
}
