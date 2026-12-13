//! Process-boundary coverage of Project retirement during scoped launch.
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::Duration;

use crate::automations::authority_projection::AutomationAuthorityConsumerProjection;
use crate::automations::scoped_read::admission::pin_harness_for_test;
use crate::automations::trusted_launch::{
    prepare_for_spawn,
    test_support::{r0, scope, Fixture},
    LaunchRefusal, ScopedLaunch,
};

const REPLAY: &str = "COVEN_TEST_PROJECT_LAUNCH_REPLAY";
const BEFORE_SPAWN: i32 = 72;
const RETIRED: i32 = 73;

#[derive(serde::Serialize, serde::Deserialize)]
struct Replay {
    home: PathBuf,
    program: PathBuf,
    project: PathBuf,
    session: String,
    harness: String,
    projection: AutomationAuthorityConsumerProjection,
}

#[test]
#[ignore = "subprocess entry for the Project launch crash test"]
fn replay_in_fresh_process() {
    let replay: Replay = serde_json::from_str(&std::env::var(REPLAY).unwrap()).unwrap();
    let conn = crate::store::open_store(&crate::api::store_path(&replay.home)).unwrap();
    pin_harness_for_test(&replay.program);
    let launch = ScopedLaunch {
        coven_home: &replay.home,
        projection: &replay.projection,
        harness: &replay.harness,
        session_id: &replay.session,
        project: &replay.project,
        program: &replay.program,
        relay: Path::new("/usr/local/bin/coven"),
        owner_home: None,
        deadline: None,
    };
    let workload = match prepare_for_spawn(&conn, &launch, chrono::Utc::now()) {
        Ok(workload) => workload,
        Err(LaunchRefusal::ProjectMismatch) => process::exit(RETIRED),
        Err(error) => panic!("unexpected launch refusal: {error}"),
    };
    conn.busy_timeout(Duration::ZERO).unwrap();
    workload
        .startup
        .spawn::<()>(|| {
            // The OS spawn callback is reached with the admission writer held.
            // Exit without unwinding, before any workload can be created.
            let blocked = conn.execute_batch("BEGIN IMMEDIATE").unwrap_err();
            assert_eq!(
                blocked.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy)
            );
            process::exit(BEFORE_SPAWN);
        })
        .unwrap();
}

#[test]
fn crash_before_spawn_cannot_replay_a_retired_enrollment() {
    let fixture = Fixture::new();
    fixture.create("notes", r0(vec![scope("notes/today.md", false)]), "ACTIVE");
    let (_, launch) = fixture.dispatch("notes");
    let replay = Replay {
        home: fixture.home.path().to_owned(),
        program: fixture.program.clone(),
        project: launch.cwd.into(),
        session: launch.id,
        harness: launch.harness,
        projection: launch.projection,
    };
    let run = || {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "projects::spawn_tests::replay_in_fresh_process",
            ])
            .env(REPLAY, serde_json::to_string(&replay).unwrap())
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(run(), Some(BEFORE_SPAWN));
    // A new writer can retire the enrollment after the crashed process releases
    // its reservation. Keep the same directory so only the generation changes.
    super::relocate(
        &fixture.home.conn,
        replay.projection.project_id.as_str(),
        replay.projection.workspace_id.as_str(),
        &fixture.project,
    )
    .unwrap();
    assert_eq!(run(), Some(RETIRED));
}
