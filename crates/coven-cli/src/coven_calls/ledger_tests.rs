use super::super::{emit_running, emit_terminal, load_calls, reconcile_copy_at_start};
use super::*;

const AT: &str = "2026-12-15T10:00:00.000Z";

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn store(home: &Path) -> Connection {
    crate::store::open_store(&crate::api::store_path(home)).unwrap()
}

fn call(id: &str, status: &str, session: Option<&str>) -> CovenCallRecord {
    CovenCallRecord {
        id: id.to_string(),
        caller_familiar_id: "nova".to_string(),
        callee_familiar_id: "sage".to_string(),
        request: format!("request of {id}"),
        status: status.to_string(),
        created_at: AT.to_string(),
        ended_at: (status != "running").then(|| AT.to_string()),
        session_id: session.map(str::to_string),
        artifact: (status == "completed").then(|| format!("result of {id}")),
        artifact_truncated: None,
        parent_session_id: None,
        status_source: None,
    }
}

/// A daemon start, with the work it leaves to a thread finished.
fn start(home: &Path) {
    if let Some(thread) = reconcile_copy_at_start(home) {
        thread.join().unwrap();
    }
}

/// The file as another program reads it.
fn copy(home: &Path) -> Vec<CovenCallRecord> {
    load_file(&calls_path(home)).unwrap().calls
}

/// What a Coven that knows only the file does: read it, change it, replace it.
fn older_coven_writes(home: &Path, change: impl FnOnce(&mut Vec<CovenCallRecord>)) {
    let path = calls_path(home);
    let mut file = load_file(&path).unwrap();
    change(&mut file.calls);
    save_file(&path, &file).unwrap();
}

fn rows(home: &Path) -> Vec<CovenCallRecord> {
    select(&store(home), CallFilter::default()).unwrap()
}

fn ids(calls: &[CovenCallRecord]) -> Vec<&str> {
    calls.iter().map(|call| call.id.as_str()).collect()
}

#[test]
fn an_existing_file_is_imported_whole_and_in_order() {
    let home = home();
    let history = vec![
        call("old-1", "running", None),
        call("old-2", "completed", Some("s-2")),
        call("old-3", "running", Some("s-3")),
        call("old-4", "cancelled", Some("s-4")),
    ];
    older_coven_writes(home.path(), |calls| calls.clone_from(&history));
    let before = fs::read(calls_path(home.path())).unwrap();

    start(home.path());

    assert_eq!(rows(home.path()), history);
    assert_eq!(
        fs::read(calls_path(home.path())).unwrap(),
        before,
        "a file that already says everything is not rewritten"
    );

    let new = emit_running(home.path(), "nova", "sage", "Next", None).unwrap();
    assert_eq!(
        ids(&copy(home.path())),
        ["old-1", "old-2", "old-3", "old-4", new.as_str()]
    );
}

/// `coven run` may be the first thing an upgraded Coven does.
#[test]
fn the_first_recorded_call_imports_the_file_before_itself() {
    let home = home();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", None))
    });

    let new = emit_running(home.path(), "nova", "sage", "Next", None).unwrap();

    assert_eq!(ids(&rows(home.path())), ["old-1", new.as_str()]);
    assert_eq!(copy(home.path()), rows(home.path()));
}

#[test]
fn importing_again_changes_nothing() {
    let home = home();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", None));
        calls.push(call("old-2", "completed", Some("s-2")));
    });
    start(home.path());
    let stored = rows(home.path());

    // The same records again in a file that looks new, as after a restore
    // from a backup.
    older_coven_writes(home.path(), |_| {});
    start(home.path());
    start(home.path());

    assert_eq!(rows(home.path()), stored);
    assert_eq!(copy(home.path()), stored);
}

#[test]
fn a_file_that_does_not_parse_is_an_error_and_changes_nothing() {
    let home = home();
    let damaged = br#"{"version":1,"calls":[{"id":"old-1","#;
    fs::write(calls_path(home.path()), damaged).unwrap();
    let conn = store(home.path());

    let error = refresh_copy(home.path(), &conn).unwrap_err();

    assert!(
        format!("{error:#}").contains("failed to parse"),
        "{error:#}"
    );
    assert!(rows(home.path()).is_empty());
    assert_eq!(fs::read(calls_path(home.path())).unwrap(), damaged);
    assert!(
        read(home.path(), Some(&conn), CallFilter::default()).is_err(),
        "a read must not pass a damaged file off as an empty one"
    );
}

#[test]
fn a_call_is_recorded_beside_a_damaged_file_and_joins_it_once_repaired() {
    let home = home();
    fs::write(calls_path(home.path()), "{ not json").unwrap();

    let new = emit_running(home.path(), "nova", "sage", "Work", None).unwrap();

    assert_eq!(ids(&rows(home.path())), [new.as_str()]);
    assert_eq!(
        fs::read_to_string(calls_path(home.path())).unwrap(),
        "{ not json",
        "the damaged file is left for its owner to repair"
    );

    fs::remove_file(calls_path(home.path())).unwrap();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", None))
    });
    start(home.path());

    assert_eq!(ids(&rows(home.path())), [new.as_str(), "old-1"]);
    assert_eq!(copy(home.path()), rows(home.path()));
}

#[test]
fn a_call_is_recorded_when_the_copy_is_not_even_a_file() {
    let home = home();
    fs::create_dir(calls_path(home.path())).unwrap();

    let new = emit_running(home.path(), "nova", "sage", "Work", None).unwrap();

    assert_eq!(ids(&rows(home.path())), [new.as_str()]);
    assert!(calls_path(home.path()).is_dir(), "left for its owner");
}

#[test]
fn an_older_coven_can_take_over_and_hand_back() {
    let home = home();
    let open = emit_running(home.path(), "nova", "sage", "Open", Some("s-1")).unwrap();
    let closed = emit_running(home.path(), "nova", "sage", "Closed", Some("s-2")).unwrap();
    let completed = CovenCallStatus::Completed;
    emit_terminal(home.path(), &closed, completed, AT, Some("Done.")).unwrap();

    // Downgraded: the file has the whole history. The older Coven closes one
    // call and records another.
    assert_eq!(ids(&copy(home.path())), [open.as_str(), closed.as_str()]);
    older_coven_writes(home.path(), |calls| {
        calls[0].status = "failed".to_string();
        calls[0].ended_at = Some(AT.to_string());
        calls.push(call("by-older", "running", None));
    });

    // Upgraded again.
    start(home.path());

    let stored = rows(home.path());
    assert_eq!(ids(&stored), [open.as_str(), closed.as_str(), "by-older"]);
    assert_eq!(stored[0].status, "failed");
    assert_eq!(stored[0].ended_at.as_deref(), Some(AT));
    assert_eq!(stored[1].artifact.as_deref(), Some("Done."));
    assert_eq!(copy(home.path()), stored);
}

/// The older Coven read the file before this one closed the call, and wrote
/// it back afterwards.
#[test]
fn a_file_that_is_behind_never_reopens_or_drops_a_call() {
    let home = home();
    let first = emit_running(home.path(), "nova", "sage", "First", Some("s-1")).unwrap();
    let behind = copy(home.path());
    let completed = CovenCallStatus::Completed;
    emit_terminal(home.path(), &first, completed, AT, Some("Done.")).unwrap();
    let second = emit_running(home.path(), "nova", "sage", "Second", None).unwrap();
    older_coven_writes(home.path(), |calls| *calls = behind);

    let reported = read(
        home.path(),
        Some(&store(home.path())),
        CallFilter::default(),
    )
    .unwrap();
    start(home.path());

    let stored = rows(home.path());
    assert_eq!(ids(&stored), [first.as_str(), second.as_str()]);
    assert_eq!(stored[0].status, "completed");
    assert_eq!(stored[0].artifact.as_deref(), Some("Done."));
    assert_eq!(reported, stored, "a read before the import already says so");
    assert_eq!(copy(home.path()), stored);
}

#[test]
fn a_read_includes_what_someone_else_wrote_and_writes_nothing() {
    let home = home();
    let open = emit_running(home.path(), "nova", "sage", "Open", Some("s-1")).unwrap();
    older_coven_writes(home.path(), |calls| {
        calls[0].status = "failed".to_string();
        calls.push(call("by-older", "completed", Some("s-9")));
    });
    let file = fs::read(calls_path(home.path())).unwrap();
    let conn = crate::store::open_existing_store_read_only(&crate::api::store_path(home.path()))
        .unwrap()
        .unwrap();

    let all = read(home.path(), Some(&conn), CallFilter::default()).unwrap();
    let one = CallFilter {
        session_id: Some("s-9"),
        ..Default::default()
    };
    let filtered = read(home.path(), Some(&conn), one).unwrap();

    assert_eq!(ids(&all), [open.as_str(), "by-older"]);
    assert_eq!(all[0].status, "failed");
    assert_eq!(ids(&filtered), ["by-older"]);
    assert_eq!(rows(home.path())[0].status, "running", "nothing is stored");
    assert_eq!(fs::read(calls_path(home.path())).unwrap(), file);
}

#[test]
fn a_store_from_before_the_table_is_read_from_the_file() {
    let home = home();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", None))
    });
    let conn = Connection::open_in_memory().unwrap();

    let calls = read(home.path(), Some(&conn), CallFilter::default()).unwrap();

    assert_eq!(ids(&calls), ["old-1"]);
}

/// As when Coven is killed between storing a call and copying it.
#[test]
fn a_call_stored_but_not_copied_is_kept_and_copied_at_the_next_start() {
    let home = home();
    let first = emit_running(home.path(), "nova", "sage", "First", None).unwrap();
    // A directory where the copy is staged makes writing the copy fail.
    let staged = home.path().join(super::super::CALLS_TMP_FILE);
    fs::create_dir(&staged).unwrap();

    let second = emit_running(home.path(), "nova", "sage", "Second", None).unwrap();
    let completed = CovenCallStatus::Completed;
    emit_terminal(home.path(), &first, completed, AT, None).unwrap();

    assert_eq!(ids(&copy(home.path())), [first.as_str()]);
    assert_eq!(copy(home.path())[0].status, "running");
    let reported = load_calls(home.path()).unwrap();
    assert_eq!(ids(&reported), [first.as_str(), second.as_str()]);
    assert_eq!(reported[0].status, "completed", "reads do not wait for it");

    fs::remove_dir(&staged).unwrap();
    start(home.path());

    assert_eq!(copy(home.path()), reported);
}

#[test]
fn a_deleted_copy_is_written_again_and_loses_nothing() {
    let home = home();
    let first = emit_running(home.path(), "nova", "sage", "First", None).unwrap();
    fs::remove_file(calls_path(home.path())).unwrap();
    assert_eq!(ids(&load_calls(home.path()).unwrap()), [first.as_str()]);

    start(home.path());

    assert_eq!(ids(&copy(home.path())), [first.as_str()]);
}

/// A client gives a starting daemon a few seconds to answer. Here the import
/// cannot finish before start-up returns, because the test holds its lock.
#[test]
fn starting_does_not_wait_for_the_import() {
    let home = home();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", None))
    });
    let held = lock_ledger(home.path()).unwrap();

    let import = reconcile_copy_at_start(home.path()).expect("there is a file to take in");

    assert!(rows(home.path()).is_empty());
    assert_eq!(ids(&load_calls(home.path()).unwrap()), ["old-1"]);
    drop(held);
    import.join().unwrap();
    assert_eq!(ids(&rows(home.path())), ["old-1"]);
    assert!(
        reconcile_copy_at_start(home.path()).is_none(),
        "nothing is left to do"
    );
}

#[test]
fn an_import_cut_short_is_finished_by_the_next_one() {
    let home = home();
    let history: Vec<_> = (0..=IMPORT_BATCH)
        .map(|n| call(&format!("old-{n}"), "completed", None))
        .collect();
    older_coven_writes(home.path(), |calls| calls.clone_from(&history));
    let conn = store(home.path());
    conn.execute_batch(&format!(
        "CREATE TRIGGER cut_short BEFORE INSERT ON coven_calls WHEN NEW.id = 'old-{IMPORT_BATCH}'
         BEGIN SELECT RAISE(ABORT, 'cut short'); END;"
    ))
    .unwrap();

    refresh_copy(home.path(), &conn).unwrap_err();

    assert_eq!(rows(home.path()).len(), IMPORT_BATCH, "the first batch");
    assert_eq!(load_calls(home.path()).unwrap(), history, "reads miss none");

    conn.execute_batch("DROP TRIGGER cut_short").unwrap();
    start(home.path());
    assert_eq!(rows(home.path()), history);
    assert_eq!(copy(home.path()), history);
}

/// The store takes other changes between two batches, and a file that was
/// complete when the import began is then behind.
#[test]
fn a_call_closed_during_an_import_reaches_the_copy() {
    let home = home();
    older_coven_writes(home.path(), |calls| {
        calls.push(call("old-1", "running", Some("s-1")));
        calls.push(call("old-2", "running", Some("s-2")));
    });
    let conn = store(home.path());
    conn.execute_batch(
        "CREATE TRIGGER other_writer AFTER INSERT ON coven_calls WHEN NEW.id = 'old-2'
         BEGIN
             UPDATE coven_calls SET status = 'cancelled' WHERE id = 'old-1';
             UPDATE coven_calls_copy SET revision = revision + 1;
         END;",
    )
    .unwrap();

    refresh_copy(home.path(), &conn).unwrap();

    assert_eq!(copy(home.path())[0].status, "cancelled");
    assert_eq!(copy(home.path()), rows(home.path()));
}

#[test]
fn a_home_without_calls_gets_no_copy() {
    let home = home();
    start(home.path());
    assert!(!calls_path(home.path()).exists());
}

/// What the daemon does for every session that exits. A file it opened would
/// fail here, and the lookup must not grow with the number of calls.
#[test]
fn an_unrelated_exit_is_one_indexed_lookup_and_never_opens_the_file() {
    let home = home();
    let conn = store(home.path());
    for status in ["running", "completed"] {
        insert(&conn, &call(status, status, Some("s-other"))).unwrap();
    }
    fs::write(calls_path(home.path()), "{ not json").unwrap();

    let changed =
        super::super::settle_session(home.path(), &conn, "s-unrelated", Some("text")).unwrap();

    assert!(!changed);
    let plan: String = conn
        .query_row(
            "EXPLAIN QUERY PLAN
             SELECT status FROM coven_calls WHERE session_id = ?1",
            ["s-unrelated"],
            |row| row.get(3),
        )
        .unwrap();
    assert!(
        plan.contains("SEARCH") && plan.contains("idx_coven_calls_session"),
        "{plan}"
    );
}

#[test]
fn session_call_presence_classifies_none_open_closed_and_mixed_sessions() {
    let home = home();
    let conn = store(home.path());
    insert(&conn, &call("closed-1", "cancelled", Some("s-closed"))).unwrap();
    insert(&conn, &call("open-1", "running", Some("s-open"))).unwrap();
    insert(&conn, &call("mixed-closed", "completed", Some("s-mixed"))).unwrap();
    insert(&conn, &call("mixed-open", "running", Some("s-mixed"))).unwrap();

    assert_eq!(
        session_call_presence(&conn, "s-missing").unwrap(),
        SessionCallPresence::None
    );
    assert_eq!(
        session_call_presence(&conn, "s-closed").unwrap(),
        SessionCallPresence::ClosedOnly
    );
    assert_eq!(
        session_call_presence(&conn, "s-open").unwrap(),
        SessionCallPresence::Open
    );
    assert_eq!(
        session_call_presence(&conn, "s-mixed").unwrap(),
        SessionCallPresence::Open
    );
}

#[test]
fn settlement_copy_action_reconciles_closed_calls_only_when_copy_lags() {
    use SessionCallPresence::{ClosedOnly, None as Absent, Open};
    use SettlementCopyAction::{Refresh, Skip};

    for (presence, closed_by_caller, terminal, behind, expected) in [
        // Winning writer always refreshes.
        (Open, true, true, true, Refresh),
        (Open, true, true, false, Refresh),
        // Unrelated session never refreshes even if another call lags.
        (Absent, false, false, true, Skip),
        (Absent, false, true, true, Skip),
        (Absent, false, false, false, Skip),
        // Live / non-terminal open call never refreshes.
        (Open, false, false, true, Skip),
        (Open, false, false, false, Skip),
        // Open call that lost a concurrent close on a terminal session reconciles when behind.
        (Open, false, true, true, Refresh),
        (Open, false, true, false, Skip),
        // Already-closed call reconciles only when the copy revision lags.
        (ClosedOnly, false, false, true, Refresh),
        (ClosedOnly, false, true, true, Refresh),
        (ClosedOnly, false, false, false, Skip),
        (ClosedOnly, false, true, false, Skip),
    ] {
        assert_eq!(
            settlement_copy_action(presence, closed_by_caller, terminal, behind),
            expected,
            "presence={presence:?} closed={closed_by_caller} terminal={terminal} behind={behind}"
        );
    }
}

#[test]
fn copy_revision_is_behind_detects_unpublished_store_close_without_opening_file() {
    let home = home();
    let conn = store(home.path());
    record(home.path(), &conn, &call("c-1", "running", Some("s-1"))).unwrap();
    assert!(!copy_revision_is_behind(&conn).unwrap());

    let closing = Closing {
        status: CovenCallStatus::Cancelled,
        ended_at: AT,
        artifact: None,
        artifact_truncated: false,
    };
    assert!(close_session_call(&conn, "s-1", &closing).unwrap());
    // Replace the copy with invalid JSON to prove the revision check never reads it.
    fs::write(calls_path(home.path()), "{ not json").unwrap();
    assert!(copy_revision_is_behind(&conn).unwrap());
}

#[test]
fn a_record_made_during_an_interrupted_import_follows_the_entire_history() {
    let home = home();
    let mut expected: Vec<_> = (0..=IMPORT_BATCH)
        .map(|n| call(&format!("old-{n}"), "completed", None))
        .collect();
    older_coven_writes(home.path(), |calls| calls.clone_from(&expected));
    let conn = store(home.path());
    // Force the same fallback as a copy lock timeout, without sleeping.
    conn.execute_batch(&format!(
        "CREATE TRIGGER stop_import BEFORE INSERT ON coven_calls WHEN NEW.id = 'old-{IMPORT_BATCH}'
         BEGIN SELECT RAISE(ABORT, 'interrupted'); END;"
    ))
    .unwrap();
    for id in ["new-a", "new-b"] {
        let new = call(id, "completed", None);
        record(home.path(), &conn, &new).unwrap();
        expected.push(new);
    }
    assert_eq!(ids(&load_calls(home.path()).unwrap()), ids(&expected));
    conn.execute_batch("DROP TRIGGER stop_import").unwrap();
    drop(conn);
    start(home.path());
    assert_eq!(ids(&rows(home.path())), ids(&expected));
    assert_eq!(copy(home.path()), expected);
}

#[test]
fn a_replacement_immediately_after_publication_is_imported() {
    let home = home();
    let conn = store(home.path());
    let first = call("first", "completed", None);
    let external = call("external", "completed", None);
    record(home.path(), &conn, &first).unwrap();
    fs::remove_file(calls_path(home.path())).unwrap();
    let mut replaced = false;
    refresh_with(home.path(), &conn, |path, file| {
        let identity = save_file(path, file)?;
        if !replaced {
            replaced = true;
            older_coven_writes(home.path(), |calls| calls.push(external.clone()));
        }
        Ok(identity)
    })
    .unwrap();
    assert!(replaced);
    assert_eq!(rows(home.path()), [first, external]);
    assert_eq!(copy(home.path()), rows(home.path()));
}

#[cfg(unix)]
#[test]
fn reset_preparation_refuses_a_link_to_another_store() {
    let source = home();
    let target = home();
    let conn = store(source.path());
    record(source.path(), &conn, &call("private", "completed", None)).unwrap();
    std::os::unix::fs::symlink(
        crate::api::store_path(source.path()),
        crate::api::store_path(target.path()),
    )
    .unwrap();
    assert!(prepare_reset(target.path()).is_err());
    assert!(!calls_path(target.path()).exists());
}
