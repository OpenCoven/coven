use super::*;

#[test]
fn inserts_and_lists_sessions() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let session = session_record("session-1", "2026-04-27T06:00:00Z");

    insert_session(&conn, &session)?;

    assert_eq!(list_sessions(&conn)?, vec![session]);
    Ok(())
}

#[test]
fn creates_schema_idempotently_by_opening_same_db_twice() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let first_conn = open_store(&path)?;
    insert_session(
        &first_conn,
        &session_record("session-1", "2026-04-27T06:00:00Z"),
    )?;
    drop(first_conn);

    let second_conn = open_store(&path)?;
    let sessions = list_sessions(&second_conn)?;

    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "session-1");
    Ok(())
}

#[cfg(unix)]
#[test]
fn open_store_restricts_directory_and_database_permissions() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    let store_dir = temp_dir.path().join("public-coven");
    std::fs::create_dir(&store_dir)?;
    std::fs::set_permissions(&store_dir, std::fs::Permissions::from_mode(0o755))?;
    let path = store_dir.join("coven.db");

    let conn = open_store(&path)?;
    drop(conn);

    let dir_mode = std::fs::symlink_metadata(&store_dir)?.permissions().mode() & 0o777;
    let file_mode = std::fs::symlink_metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(file_mode, 0o600);
    Ok(())
}

#[cfg(unix)]
#[test]
fn open_store_repairs_existing_world_readable_database() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    std::fs::write(&path, b"")?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;

    let conn = open_store(&path)?;
    drop(conn);

    let file_mode = std::fs::symlink_metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    Ok(())
}

#[cfg(unix)]
#[test]
fn open_store_refuses_symlinked_database() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let target = temp_dir.path().join("target.db");
    let link = temp_dir.path().join("coven.db");
    std::fs::write(&target, b"")?;
    symlink(&target, &link)?;

    let error = open_store(&link).unwrap_err();

    assert!(
        error.to_string().contains("symlinked Coven store file"),
        "unexpected error: {error:?}"
    );
    Ok(())
}

#[test]
fn a_template_store_is_the_store_initialization_leaves() -> Result<()> {
    fn describe(conn: &Connection) -> Result<Vec<String>> {
        let mut facts = vec![
            conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?
                .to_string(),
            conn.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))?,
            conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
        ];
        let mut statement = conn
            .prepare("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY type, name")?;
        let schema = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (kind, name, table, sql) in schema {
            let rows = if kind == "table" && !name.starts_with("sqlite_") {
                conn.query_row(&format!("SELECT count(*) FROM \"{name}\""), [], |row| {
                    row.get::<_, i64>(0)
                })?
            } else {
                0
            };
            facts.push(format!("{kind}|{name}|{table}|{sql:?}|{rows}"));
        }
        Ok(facts)
    }

    let temp = tempfile::tempdir()?;
    let fresh_path = temp.path().join("fresh").join("store.sqlite");
    initialize_store(&fresh_path)?;
    let fresh = open_store(&fresh_path)?;
    let copied_path = temp.path().join("copied").join("store.sqlite");
    let copied = open_store_from_initialized_template(&copied_path)?;

    assert_eq!(describe(&copied)?, describe(&fresh)?);
    assert_eq!(initialization_count(&copied_path), 1);
    #[cfg(unix)]
    for path in [&copied_path, &copied_path.with_file_name("")] {
        let mode = std::fs::metadata(path)?.permissions().mode() & 0o077;
        assert_eq!(mode, 0, "{} is readable beyond its owner", path.display());
    }
    // The copy is a separate store: a write to it is not seen by the next.
    copied.execute_batch("CREATE TABLE scenario_only (id INTEGER)")?;
    let next = open_store_from_initialized_template(&temp.path().join("next.sqlite"))?;
    assert_eq!(describe(&next)?, describe(&fresh)?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn ensure_private_store_directory_refuses_symlinked_directory() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let target = temp_dir.path().join("target-dir");
    let link = temp_dir.path().join("coven-home");
    std::fs::create_dir(&target)?;
    symlink(&target, &link)?;

    let error = ensure_private_store_directory(&link).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("symlinked Coven store directory"),
        "unexpected error: {error:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn existing_store_openers_refuse_symlinked_database() -> Result<()> {
    use std::os::unix::fs::symlink;

    let temp_dir = tempfile::tempdir()?;
    let target = temp_dir.path().join("target.db");
    let link = temp_dir.path().join("coven.db");
    drop(open_store(&target)?);
    symlink(&target, &link)?;

    let read_only = open_existing_store_read_only(&link).unwrap_err();
    assert!(
        read_only.to_string().contains("symlinked Coven store file"),
        "unexpected read-only error: {read_only:?}"
    );

    let writable = open_existing_store_writable(&link).unwrap_err();
    assert!(
        writable.to_string().contains("symlinked Coven store file"),
        "unexpected writable error: {writable:?}"
    );

    // The refusal is a no-follow check on the link itself: a dangling link
    // is refused rather than reported as a missing store.
    std::fs::remove_file(&target)?;
    let dangling = open_existing_store_read_only(&link).unwrap_err();
    assert!(
        dangling.to_string().contains("symlinked Coven store file"),
        "unexpected dangling-link error: {dangling:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn existing_store_openers_restrict_permissive_database() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    drop(open_store(&path)?);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;

    drop(open_existing_store_read_only(&path)?.expect("store exists"));
    let file_mode = std::fs::symlink_metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660))?;
    drop(open_existing_store_writable(&path)?.expect("store exists"));
    let file_mode = std::fs::symlink_metadata(&path)?.permissions().mode() & 0o777;
    assert_eq!(file_mode, 0o600);
    Ok(())
}

#[test]
fn existing_store_openers_refuse_non_regular_database() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    std::fs::create_dir(&path)?;

    let error = open_existing_store_read_only(&path).unwrap_err();

    assert!(
        error.to_string().contains("is not a regular file"),
        "unexpected error: {error:?}"
    );
    Ok(())
}

#[test]
fn node_dispatch_transport_and_last_error_persist_across_reopen() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let conn = open_store(&path)?;
    let node = NodeRecord {
        node_id: "node-gpu".to_string(),
        role: "compute_executor".to_string(),
        transport: "ssh".to_string(),
        transport_config_json: Some(r#"{"kind":"ssh","host":"executor.internal"}"#.to_string()),
        capabilities_json: r#"["shell","gpu"]"#.to_string(),
        available: false,
        queue_pressure: 0,
        last_health_at: "2026-07-06T00:00:00Z".to_string(),
        last_error: Some("connection refused".to_string()),
        registered_at: "2026-07-06T00:00:00Z".to_string(),
        updated_at: "2026-07-06T00:00:00Z".to_string(),
    };
    upsert_node(&conn, &node)?;
    drop(conn);

    let reopened = open_store(&path)?;
    let record = get_node(&reopened, "node-gpu")?.expect("node persists");
    assert_eq!(
        record.transport_config_json.as_deref(),
        Some(r#"{"kind":"ssh","host":"executor.internal"}"#)
    );
    assert_eq!(record.last_error.as_deref(), Some("connection refused"));
    Ok(())
}

#[test]
fn overlapping_ward_audit_reservations_on_one_connection_are_rejected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let required = ward_audit_reservation_bytes(&conn, 1, 0)?;
    let first = WardAuditReservation::acquire(&conn, &path, "first", "first-test", required)?;

    let same_token_error =
        match WardAuditReservation::acquire(&conn, &path, "first", "first-test", required) {
            Ok(reservation) => {
                reservation.preserve()?;
                anyhow::bail!("overlapping reservation with the same token was accepted")
            }
            Err(error) => error,
        };
    assert!(same_token_error
        .to_string()
        .contains("a Ward audit reservation is already active"));

    let error = match WardAuditReservation::acquire(&conn, &path, "second", "second-test", required)
    {
        Ok(reservation) => {
            reservation.preserve()?;
            anyhow::bail!("second active reservation on one connection was accepted")
        }
        Err(error) => error,
    };
    assert!(error
        .to_string()
        .contains("a Ward audit reservation is already active"));
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token = 'second'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );

    first.finish()?;
    Ok(())
}

#[test]
fn reused_ward_audit_reservation_resizes_to_current_request() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let initial = ward_audit_reservation_bytes(&conn, 1, 0)?;
    let grown = ward_audit_reservation_bytes(&conn, 2, 0)?;
    WardAuditReservation::acquire(&conn, &path, "resize", "resize-test", initial)?.preserve()?;

    WardAuditReservation::acquire(&conn, &path, "resize", "resize-test", grown)?.preserve()?;

    assert_eq!(
        conn.query_row(
            "SELECT reserved_bytes FROM coven_ward_audit_reservations WHERE token = ?1",
            ["resize"],
            |row| row.get::<_, i64>(0),
        )?,
        i64::try_from(grown)?
    );
    Ok(())
}

#[test]
fn failed_active_marker_rolls_back_new_durable_reservation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    conn.execute_batch(
        r#"
            CREATE TEMP TRIGGER fail_activate_ward_audit_reservation
            BEFORE INSERT ON coven_active_ward_audit_reservation
            BEGIN
                SELECT RAISE(ABORT, 'injected activation failure');
            END;
            "#,
    )?;

    let required = ward_audit_reservation_bytes(&conn, 1, 0)?;
    let error =
        match WardAuditReservation::acquire(&conn, &path, "activation-fail", "test", required) {
            Ok(reservation) => {
                reservation.preserve()?;
                anyhow::bail!("activation failure test unexpectedly acquired a reservation")
            }
            Err(error) => error,
        };
    assert!(error
        .to_string()
        .contains("failed to activate Ward audit reservation"));
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token = ?1",
            ["activation-fail"],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    Ok(())
}

#[test]
fn ward_audit_reservation_can_join_an_existing_transaction() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let required = ward_audit_reservation_bytes(&conn, 1, 0)?;

    conn.execute_batch("BEGIN IMMEDIATE")?;
    let reservation =
        WardAuditReservation::acquire(&conn, &path, "joined", "joined-test", required)?;
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token = ?1",
            ["joined"],
            |row| row.get::<_, i64>(0),
        )?,
        1
    );
    reservation.preserve()?;
    conn.execute_batch("ROLLBACK")?;
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations WHERE token = ?1",
            ["joined"],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    Ok(())
}

#[test]
fn verify_store_path_rejects_a_different_store_with_the_same_token() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("original.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let required = ward_audit_reservation_bytes(&conn, 1, 0)?;
    let reservation =
        WardAuditReservation::acquire(&conn, &path, "shared-token", "original", required)?;

    let replacement_path = temp.path().join("replacement.sqlite3");
    let replacement = open_store(&replacement_path)?;
    configure_small_audit_capacity(&replacement, i64::MAX)?;
    set_store_meta(&replacement, STORE_INSTANCE_ID_KEY, "replacement-store")?;
    replacement.execute(
        "INSERT INTO coven_ward_audit_reservations (token, purpose, reserved_bytes)
             VALUES (?1, ?2, ?3)",
        params!["shared-token", "replacement", i64::try_from(required)?],
    )?;

    let error = reservation
        .verify_store_path(&replacement_path)
        .expect_err("store identity mismatch must be rejected");
    assert!(error
        .to_string()
        .contains("Ward audit store identity changed after reservation"));
    Ok(())
}

#[test]
fn executor_dispatch_records_persist_envelopes_across_reopen() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let conn = open_store(&path)?;
    let dispatched = ExecutorDispatchRecord {
        job_id: "job-1".to_string(),
        node_id: "node-gpu".to_string(),
        status: "dispatched".to_string(),
        job_json: r#"{"jobId":"job-1"}"#.to_string(),
        envelope_json: None,
        created_at: "2026-07-06T00:00:00Z".to_string(),
        updated_at: "2026-07-06T00:00:00Z".to_string(),
    };
    upsert_executor_dispatch(&conn, &dispatched)?;

    let mut completed = dispatched.clone();
    completed.status = "completed".to_string();
    completed.envelope_json = Some(r#"{"status":"completed"}"#.to_string());
    completed.updated_at = "2026-07-06T00:01:00Z".to_string();
    upsert_executor_dispatch(&conn, &completed)?;
    drop(conn);

    let reopened = open_store(&path)?;
    let record = get_executor_dispatch(&reopened, "job-1")?.expect("dispatch persists");
    assert_eq!(record.status, "completed");
    assert_eq!(
        record.envelope_json.as_deref(),
        Some(r#"{"status":"completed"}"#)
    );
    assert_eq!(record.created_at, "2026-07-06T00:00:00Z");
    assert!(get_executor_dispatch(&reopened, "job-missing")?.is_none());
    Ok(())
}

#[test]
fn executor_result_envelopes_are_append_only_and_replay_safe() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let conn = open_store(&path)?;
    let first = ExecutorResultEnvelopeRecord {
        envelope_id: "sha256:first".to_string(),
        job_id: "job-1".to_string(),
        node_id: "node-gpu".to_string(),
        envelope_json: r#"{"jobId":"job-1","status":"completed"}"#.to_string(),
        recorded_at: "2026-08-09T00:00:00Z".to_string(),
    };
    let second = ExecutorResultEnvelopeRecord {
        envelope_id: "sha256:second".to_string(),
        job_id: "job-1".to_string(),
        node_id: "node-gpu".to_string(),
        envelope_json: r#"{"jobId":"job-1","status":"failed"}"#.to_string(),
        recorded_at: "2026-08-09T00:01:00Z".to_string(),
    };

    assert!(append_executor_result_envelope(&conn, &first)?);
    assert!(!append_executor_result_envelope(&conn, &first)?);
    assert!(append_executor_result_envelope(&conn, &second)?);
    drop(conn);

    let reopened = open_store(&path)?;
    assert_eq!(
        list_executor_result_envelopes(&reopened, "job-1")?,
        vec![first, second]
    );
    Ok(())
}

#[test]
fn executor_result_envelopes_backfill_legacy_dispatch_results() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("legacy.db");
    let legacy = Connection::open(&path)?;
    legacy.execute_batch(
        "CREATE TABLE executor_dispatches (
                job_id TEXT PRIMARY KEY NOT NULL,
                node_id TEXT NOT NULL,
                status TEXT NOT NULL,
                job_json TEXT NOT NULL,
                envelope_json TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO executor_dispatches (
                job_id, node_id, status, job_json, envelope_json, created_at, updated_at
            ) VALUES (
                'job-legacy',
                'node-legacy',
                'completed',
                '{\"jobId\":\"job-legacy\"}',
                '{\"jobId\":\"job-legacy\",\"status\":\"completed\"}',
                '2026-07-06T00:00:00Z',
                '2026-07-06T00:01:00Z'
            );",
    )?;
    drop(legacy);

    let conn = open_store(&path)?;
    let records = list_executor_result_envelopes(&conn, "job-legacy")?;

    assert_eq!(records.len(), 1);
    assert_eq!(records[0].envelope_id, "legacy:job-legacy");
    assert_eq!(records[0].node_id, "node-legacy");
    assert_eq!(records[0].recorded_at, "2026-07-06T00:01:00Z");
    Ok(())
}

#[test]
fn stores_and_retrieves_repository_locations() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let repo = RepositoryRecord {
        id: "openclaw".to_string(),
        path: "/repo/openclaw".to_string(),
        package_name: Some("openclaw".to_string()),
        created_at: "2026-05-24T05:00:00Z".to_string(),
        updated_at: "2026-05-24T05:00:00Z".to_string(),
    };

    upsert_repository(&conn, &repo)?;

    assert_eq!(get_repository(&conn, "openclaw")?, Some(repo));
    Ok(())
}

#[test]
fn repository_locations_are_updated_without_changing_created_at() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    upsert_repository(
        &conn,
        &RepositoryRecord {
            id: "openclaw".to_string(),
            path: "/old/openclaw".to_string(),
            package_name: Some("openclaw".to_string()),
            created_at: "2026-05-24T05:00:00Z".to_string(),
            updated_at: "2026-05-24T05:00:00Z".to_string(),
        },
    )?;

    upsert_repository(
        &conn,
        &RepositoryRecord {
            id: "openclaw".to_string(),
            path: "/new/openclaw".to_string(),
            package_name: Some("@openclaw/openclaw".to_string()),
            created_at: "2026-05-24T06:00:00Z".to_string(),
            updated_at: "2026-05-24T06:00:00Z".to_string(),
        },
    )?;

    assert_eq!(
        get_repository(&conn, "openclaw")?,
        Some(RepositoryRecord {
            id: "openclaw".to_string(),
            path: "/new/openclaw".to_string(),
            package_name: Some("@openclaw/openclaw".to_string()),
            created_at: "2026-05-24T05:00:00Z".to_string(),
            updated_at: "2026-05-24T06:00:00Z".to_string(),
        })
    );
    Ok(())
}

#[test]
fn missing_store_does_not_open_read_only() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let store_path = temp_dir.path().join("missing.db");

    let conn = open_existing_store_read_only(&store_path)?;

    assert!(conn.is_none());
    assert!(!store_path.exists());
    Ok(())
}

#[test]
fn repositories_table_exists_detects_missing_table() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let store_path = temp_dir.path().join("legacy.db");
    let conn = Connection::open(&store_path)?;
    conn.execute(
        "CREATE TABLE sessions (
                id TEXT PRIMARY KEY NOT NULL
            )",
        [],
    )?;
    drop(conn);

    let conn = open_existing_store_read_only(&store_path)?.expect("store should exist");

    assert!(!repositories_table_exists(&conn)?);
    Ok(())
}

#[test]
fn store_initialization_boundary_creates_schema_once_before_lightweight_opens() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");

    let unopened = open_initialized_store(&path)?;
    assert!(list_sessions(&unopened).is_err());
    drop(unopened);

    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;
    assert!(list_sessions(&conn)?.is_empty());
    Ok(())
}

#[test]
fn open_store_retains_initialization_wal_without_close_and_reopen() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join("coven.sqlite3");
    let conn = open_store(&path)?;
    let wal = wal_path(&path);
    let wal_bytes = std::fs::metadata(&wal)?.len();
    assert!(
            wal_bytes > 32,
            "initialization WAL was checkpointed and reopened before returning the connection: {wal_bytes} bytes"
        );
    assert!(
        conn.is_autocommit(),
        "initialization left a transaction open"
    );
    for pragma in ["foreign_keys", "recursive_triggers"] {
        assert_eq!(
            conn.pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))?,
            1
        );
    }
    // WAL + NORMAL: durable across a daemon crash, no fsync per commit.
    assert_eq!(
        conn.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        conn.pragma_query_value(None, "temp_store", |row| row.get::<_, i64>(0))?,
        2,
        "temp objects must stay in memory"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM sqlite_temp_master WHERE type = 'trigger' AND name = ?1",
            [schema::WARD_AUDIT_CAPACITY_TRIGGER],
            |row| row.get::<_, i64>(0),
        )?,
        1,
        "the retained connection must have runtime audit-capacity enforcement"
    );
    let reader = open_initialized_store(&path)?;
    assert!(list_sessions(&reader)?.is_empty());
    let busy = reader.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0)
    })?;
    assert_eq!(
        busy, 0,
        "the retained connection must not pin a read transaction"
    );
    drop(reader);
    drop(conn);
    assert!(
        !wal.exists(),
        "normal final close must still clean up the WAL"
    );
    Ok(())
}

#[test]
fn open_store_recovers_retained_initialization_wal_after_process_exit() -> Result<()> {
    const CHILD_STORE_ENV: &str = "COVEN_TEST_STARTUP_WAL_RECOVERY_PATH";
    if let Some(path) = std::env::var_os(CHILD_STORE_ENV) {
        let path = PathBuf::from(path);
        let conn = open_store(&path)?;
        assert!(std::fs::metadata(wal_path(&path))?.len() > 32);
        assert!(conn.is_autocommit());
        conn.execute(
            "INSERT INTO store_meta(key, value) VALUES ('synthetic-startup-recovery', 'committed')",
            [],
        )?;
        // Exit without SQLite connection destructors: recovery must use WAL.
        std::process::exit(0);
    }

    let home = tempfile::tempdir()?;
    let path = home.path().join("coven.sqlite3");
    let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "store::tests::sessions_and_events::open_store_recovers_retained_initialization_wal_after_process_exit",
                "--nocapture",
            ])
            .env(CHILD_STORE_ENV, &path)
            .output()?;
    assert!(
        child.status.success(),
        "startup WAL subprocess failed:\n{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(std::fs::metadata(wal_path(&path))?.len() > 32);
    let recovered = open_store(&path)?;
    assert_eq!(
        recovered.query_row(
            "SELECT value FROM store_meta WHERE key = 'synthetic-startup-recovery'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        "committed"
    );
    assert_eq!(
        recovered.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))?,
        "ok"
    );
    assert_ward_audit_schema_state(
        &recovered,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn open_store_only_initializes_an_unseen_path_once_per_process() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");

    drop(open_store(&path)?);
    assert_eq!(initialization_count(&path), 1);
    drop(open_store(&path)?);
    assert_eq!(initialization_count(&path), 1);
    Ok(())
}

#[test]
fn concurrent_store_initialization_serializes_migrations() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles = (0..2)
        .map(|_| {
            let path = path.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                initialize_store(&path)
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("initializer thread panicked")?;
    }
    let conn = open_initialized_store(&path)?;
    assert!(list_sessions(&conn)?.is_empty());
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn lists_newest_sessions_first() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let older = session_record("older", "2026-04-27T06:00:00Z");
    let newer = session_record("newer", "2026-04-27T07:00:00Z");

    insert_session(&conn, &older)?;
    insert_session(&conn, &newer)?;

    let ids = list_sessions(&conn)?
        .into_iter()
        .map(|session| session.id)
        .collect::<Vec<_>>();

    assert_eq!(ids, vec!["newer", "older"]);
    Ok(())
}

#[test]
fn list_session_page_continues_in_created_at_and_id_order() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    for (id, created_at) in [
        ("oldest", "2026-04-27T06:00:00Z"),
        ("middle-a", "2026-04-27T07:00:00Z"),
        ("middle-b", "2026-04-27T07:00:00Z"),
        ("newest", "2026-04-27T08:00:00Z"),
    ] {
        insert_session(&conn, &session_record(id, created_at))?;
    }

    let first = list_session_page(
        &conn,
        SessionListQuery {
            limit: 2,
            cursor: None,
            include_archived: false,
        },
    )?;
    assert_eq!(
        first
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["newest", "middle-b"]
    );
    let second = list_session_page(
        &conn,
        SessionListQuery {
            limit: 2,
            cursor: first.next_cursor.as_deref(),
            include_archived: false,
        },
    )?;
    assert_eq!(
        second
            .sessions
            .iter()
            .map(|session| session.id.as_str())
            .collect::<Vec<_>>(),
        vec!["middle-a", "oldest"]
    );
    assert!(second.next_cursor.is_none());
    Ok(())
}

#[test]
fn list_session_page_rejects_invalid_limits_and_cursors() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;

    for limit in [0, MAX_SESSION_PAGE_LIMIT + 1] {
        assert!(list_session_page(
            &conn,
            SessionListQuery {
                limit,
                cursor: None,
                include_archived: false,
            },
        )
        .is_err());
    }
    assert!(list_session_page(
        &conn,
        SessionListQuery {
            limit: 1,
            cursor: Some("not-a-valid-cursor"),
            include_archived: false,
        },
    )
    .is_err());
    Ok(())
}

#[test]
fn list_session_page_respects_archived_filter() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("active", "2026-04-27T06:00:00Z"))?;
    insert_session(&conn, &session_record("archived", "2026-04-27T07:00:00Z"))?;
    archive_session(&conn, "archived", "2026-04-27T08:00:00Z")?;

    for (include_archived, expected_ids) in
        [(false, vec!["active"]), (true, vec!["archived", "active"])]
    {
        let page = list_session_page(
            &conn,
            SessionListQuery {
                limit: 10,
                cursor: None,
                include_archived,
            },
        )?;
        assert_eq!(
            page.sessions
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            expected_ids
        );
    }
    Ok(())
}

#[test]
fn adds_exit_code_column_to_existing_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_root TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    title TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );",
        )?;
    }

    let conn = open_store(&path)?;
    let session = session_record("session-1", "2026-04-27T06:00:00Z");
    insert_session(&conn, &session)?;
    update_session_status(
        &conn,
        "session-1",
        "completed",
        Some(0),
        "2026-04-27T06:01:00Z",
    )?;

    assert_eq!(list_sessions(&conn)?[0].exit_code, Some(0));
    Ok(())
}

#[test]
fn updates_session_status_and_exit_code() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let session = session_record("session-1", "2026-04-27T06:00:00Z");
    insert_session(&conn, &session)?;

    update_session_status(
        &conn,
        "session-1",
        "completed",
        Some(0),
        "2026-04-27T06:01:00Z",
    )?;

    let sessions = list_sessions(&conn)?;
    assert_eq!(sessions[0].status, "completed");
    assert_eq!(sessions[0].exit_code, Some(0));
    assert_eq!(sessions[0].updated_at, "2026-04-27T06:01:00Z");
    Ok(())
}

#[test]
fn conditionally_updates_session_status_only_from_expected_current_status() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let mut session = session_record("session-1", "2026-04-27T06:00:00Z");
    session.status = "running".to_string();
    insert_session(&conn, &session)?;

    assert!(update_session_status_if_current(
        &conn,
        "session-1",
        "running",
        "killed",
        None,
        "2026-04-27T06:01:00Z",
    )?);
    assert!(!update_session_status_if_current(
        &conn,
        "session-1",
        "running",
        "failed",
        Some(1),
        "2026-04-27T06:02:00Z",
    )?);

    let stored = get_session(&conn, "session-1")?.expect("session should exist");
    assert_eq!(stored.status, "killed");
    assert_eq!(stored.exit_code, None);
    assert_eq!(stored.updated_at, "2026-04-27T06:01:00Z");
    Ok(())
}

#[test]
fn activation_compare_and_set_never_overwrites_terminal() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;

    for status in ["failed", "completed", "cancelled"] {
        let mut session = session_record(status, "2026-04-27T06:00:00Z");
        session.status = status.to_string();
        session.exit_code = Some(17);
        insert_session(&conn, &session)?;

        assert!(!update_session_status_if_current(
            &conn,
            status,
            "created",
            "running",
            None,
            "2026-04-27T07:00:00Z",
        )?);
        assert_eq!(get_session(&conn, status)?, Some(session));
    }
    Ok(())
}

#[test]
fn direct_owner_protects_only_its_own_row_during_recovery() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join("coven.sqlite3");
    let conn = open_store(&path)?;
    let now = "2026-04-27T07:00:00Z";
    let owners = ["direct", "slow"]
        .map(|id| direct_owner::claim(home.path(), id))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    for (id, status, external) in [
        ("direct", "running", false),
        ("slow", "created", false),
        ("daemon", "running", false),
        ("external", "running", true),
        ("done", "completed", false),
        ("legacy", "created", false),
    ] {
        let mut row = session_record(id, "2026-04-27T06:00:00Z");
        row.status = status.into();
        row.external = external;
        row.conversation_id = Some("shared-history".into());
        insert_session(&conn, &row)?;
    }
    let other = open_store(&path)?;
    assert_eq!(mark_running_sessions_orphaned(&other, now)?, 1);
    assert_eq!(mark_stale_created_sessions_failed(&other, now, now)?, 1);
    assert_eq!(mark_running_sessions_orphaned(&other, now)?, 0);
    assert_eq!(mark_stale_created_sessions_failed(&other, now, now)?, 0);
    for (id, expected) in [
        ("direct", "running"),
        ("slow", "created"),
        ("daemon", "orphaned"),
        ("external", "running"),
        ("done", "completed"),
        ("legacy", "failed"),
    ] {
        assert_eq!(get_session(&conn, id)?.unwrap().status, expected);
    }
    // An owner can finish between the snapshot and the guarded write.
    update_session_status(&conn, "direct", "completed", Some(0), now)?;
    drop(owners);
    assert!(!mark_session_orphaned_if_running(&other, "direct", now)?);
    assert_eq!(mark_stale_created_sessions_failed(&other, now, now)?, 1);
    assert_eq!(get_session(&conn, "direct")?.unwrap().exit_code, Some(0));
    // A durable exit arriving after recovery can resolve an orphan once.
    assert!(update_session_terminal_if_active(
        &conn,
        "daemon",
        "completed",
        Some(0),
        now,
    )?);
    assert!(!update_session_terminal_if_active(
        &other,
        "daemon",
        "failed",
        Some(1),
        now,
    )?);
    assert_eq!(mark_running_sessions_orphaned(&other, now)?, 0);
    assert_eq!(get_session(&conn, "daemon")?.unwrap().status, "completed");
    Ok(())
}

#[test]
fn direct_owner_racing_exit_and_recovery_converge_on_real_exit() -> Result<()> {
    let home = tempfile::tempdir()?;
    let path = home.path().join("coven.sqlite3");
    let conn = open_store(&path)?;
    let other = open_store(&path)?;
    let now = "2026-04-27T07:00:00Z";
    let mut row = session_record("racing", now);
    row.status = "running".into();
    insert_session(&conn, &row)?;
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| -> Result<()> {
        let start = &barrier;
        let recovery = scope.spawn(move || {
            start.wait();
            mark_running_sessions_orphaned(&other, now)
        });
        barrier.wait();
        assert!(update_session_terminal_if_active(
            &conn,
            "racing",
            "completed",
            Some(0),
            now,
        )?);
        assert!(recovery.join().unwrap()? <= 1);
        Ok(())
    })?;
    let resolved = get_session(&conn, "racing")?.unwrap();
    assert_eq!(resolved.status, "completed");
    assert_eq!(resolved.exit_code, Some(0));
    Ok(())
}

#[test]
fn marks_only_running_sessions_orphaned() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let mut running = session_record("running", "2026-04-27T06:00:00Z");
    running.status = "running".to_string();
    let mut killed = session_record("killed", "2026-04-27T06:00:00Z");
    killed.status = "killed".to_string();
    insert_session(&conn, &running)?;
    insert_session(&conn, &killed)?;

    let updated = mark_running_sessions_orphaned(&conn, "2026-04-27T07:00:00Z")?;
    let sessions = list_sessions(&conn)?;

    assert_eq!(updated, 1);
    let running = sessions
        .iter()
        .find(|session| session.id == "running")
        .unwrap();
    let killed = sessions
        .iter()
        .find(|session| session.id == "killed")
        .unwrap();
    assert_eq!(running.status, "orphaned");
    assert_eq!(running.updated_at, "2026-04-27T07:00:00Z");
    assert_eq!(killed.status, "killed");
    Ok(())
}

#[test]
fn orphan_reaper_skips_external_sessions() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;

    // A normal running session: should be orphaned.
    let mut non_external = session_record("non-external-running", "2026-04-27T06:00:00Z");
    non_external.status = "running".to_string();
    non_external.external = false;

    // An external running session: must NOT be orphaned.
    let mut external = session_record("external-running", "2026-04-27T06:00:00Z");
    external.status = "running".to_string();
    external.external = true;

    insert_session(&conn, &non_external)?;
    insert_session(&conn, &external)?;

    let updated = mark_running_sessions_orphaned(&conn, "2026-04-27T07:00:00Z")?;
    assert_eq!(updated, 1, "only the non-external session should be reaped");

    let sessions = list_sessions(&conn)?;
    let ne = sessions
        .iter()
        .find(|s| s.id == "non-external-running")
        .unwrap();
    let ex = sessions
        .iter()
        .find(|s| s.id == "external-running")
        .unwrap();
    assert_eq!(ne.status, "orphaned");
    assert_eq!(ex.status, "running", "external session must stay running");
    Ok(())
}

#[test]
fn orphans_one_session_only_while_it_is_daemon_hosted_and_running() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let mut running = session_record("running", "2026-04-27T06:00:00Z");
    running.status = "running".to_string();
    let mut neighbour = session_record("neighbour", "2026-04-27T06:00:00Z");
    neighbour.status = "running".to_string();
    let mut completed = session_record("completed", "2026-04-27T06:00:00Z");
    completed.status = "completed".to_string();
    let mut external = session_record("external", "2026-04-27T06:00:00Z");
    external.status = "running".to_string();
    external.external = true;
    for session in [&running, &neighbour, &completed, &external] {
        insert_session(&conn, session)?;
    }

    let at = "2026-04-27T07:00:00Z";
    assert!(mark_session_orphaned_if_running(&conn, "running", at)?);
    assert!(!mark_session_orphaned_if_running(&conn, "running", at)?);
    assert!(!mark_session_orphaned_if_running(&conn, "completed", at)?);
    assert!(!mark_session_orphaned_if_running(&conn, "external", at)?);
    assert!(!mark_session_orphaned_if_running(&conn, "missing", at)?);

    let sessions = list_sessions(&conn)?;
    let session = |id: &str| sessions.iter().find(|s| s.id == id).unwrap();
    assert_eq!(session("running").status, "orphaned");
    assert_eq!(session("running").updated_at, at);
    assert_eq!(session("neighbour").status, "running");
    assert_eq!(session("completed").status, "completed");
    assert_eq!(session("external").status, "running");
    Ok(())
}

#[test]
fn marks_only_stale_created_sessions_failed() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let mut stale = session_record("stale-created", "2026-04-27T06:00:00Z");
    stale.status = "created".to_string();
    let mut fresh = session_record("fresh-created", "2026-04-27T06:55:00Z");
    fresh.status = "created".to_string();
    let mut running = session_record("running", "2026-04-27T06:00:00Z");
    running.status = "running".to_string();
    insert_session(&conn, &stale)?;
    insert_session(&conn, &fresh)?;
    insert_session(&conn, &running)?;

    // Cutoff falls between the stale and fresh rows' created_at, so only
    // the stale row is provably dead.
    let updated =
        mark_stale_created_sessions_failed(&conn, "2026-04-27T06:50:00Z", "2026-04-27T07:00:00Z")?;
    let sessions = list_sessions(&conn)?;
    let by_id = |id: &str| sessions.iter().find(|session| session.id == id).unwrap();

    assert_eq!(updated, 1);
    assert_eq!(by_id("stale-created").status, "failed");
    assert_eq!(by_id("stale-created").updated_at, "2026-04-27T07:00:00Z");
    assert_eq!(by_id("fresh-created").status, "created");
    assert_eq!(by_id("running").status, "running");
    Ok(())
}

#[test]
fn stale_created_recovery_excludes_launch_adoptions_and_reservations() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let keyed_binding = execution_binding_fixture();
    let reserved_binding = execution_binding_with_attempt("reserved-attempt");

    let mut unadopted = session_record("unadopted", "2026-04-27T06:00:00Z");
    unadopted.status = "created".to_string();
    let mut keyed = session_record("keyed", "2026-04-27T06:00:01Z");
    keyed.status = "created".to_string();
    keyed.execution_binding = Some(keyed_binding.clone());
    let mut reserved = session_record("reserved", "2026-04-27T06:00:02Z");
    reserved.status = "created".to_string();
    reserved.execution_binding = Some(reserved_binding.clone());
    insert_session(&conn, &unadopted)?;
    insert_session(&conn, &keyed)?;
    insert_session(&conn, &reserved)?;

    insert_launch_adoption(
        &conn,
        "keyed-adoption",
        "keyed",
        &request_adoption_fixture("keyed-launch", &keyed_binding.request_digest),
        &keyed_binding,
        "2026-04-27T06:00:01Z",
    )?;
    schema::migrate_historical_request_adoptions(&conn)?;
    let keyed_before = get_session(&conn, "keyed")?.expect("keyed session");
    let reserved_before = get_session(&conn, "reserved")?.expect("reserved session");

    assert_eq!(
        mark_stale_created_sessions_failed(&conn, "2026-04-27T06:50:00Z", "2026-04-27T07:00:00Z",)?,
        1
    );
    assert_eq!(
        get_session(&conn, "unadopted")?
            .expect("unadopted session")
            .status,
        "failed"
    );
    assert_eq!(get_session(&conn, "keyed")?, Some(keyed_before));
    assert_eq!(get_session(&conn, "reserved")?, Some(reserved_before));
    Ok(())
}

#[test]
fn archives_and_summons_sessions_without_losing_status() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let session = session_record("session-1", "2026-04-27T06:00:00Z");
    insert_session(&conn, &session)?;

    archive_session(&conn, "session-1", "2026-04-27T07:00:00Z")?;

    assert!(list_sessions(&conn)?.is_empty());
    let archived = list_sessions_including_archived(&conn)?;
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0].status, "active");
    assert_eq!(
        archived[0].archived_at.as_deref(),
        Some("2026-04-27T07:00:00Z")
    );

    summon_session(&conn, "session-1", "2026-04-27T08:00:00Z")?;

    let active = list_sessions(&conn)?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].status, "active");
    assert_eq!(active[0].archived_at, None);
    assert_eq!(active[0].updated_at, "2026-04-27T08:00:00Z");
    Ok(())
}

#[test]
fn get_session_reads_only_the_requested_session_row() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let target = session_record("target", "2026-04-27T06:00:00Z");
    insert_session(&conn, &target)?;
    conn.execute(
        "INSERT INTO sessions (
                id, project_root, harness, title, status, created_at, updated_at, labels
            ) VALUES (
                'unrelated', '/tmp/coven-project', 'codex', 'Unrelated',
                'active', '2026-04-27T07:00:00Z', '2026-04-27T07:00:00Z', '['
            )",
        [],
    )?;

    assert_eq!(get_session(&conn, "target")?, Some(target));
    Ok(())
}

#[test]
fn sacrifices_session_and_cascades_events() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_json_event(
        &conn,
        "session-1",
        "output",
        &serde_json::json!({ "data": "hello" }),
        "2026-04-27T06:01:00Z",
    )?;

    sacrifice_session(&conn, "session-1")?;

    assert!(get_session(&conn, "session-1")?.is_none());
    assert!(list_events(&conn, "session-1")?.is_empty());
    Ok(())
}

#[test]
fn adopted_session_sacrifice_returns_typed_retention_error() -> Result<()> {
    const DENIAL: &str = "session adoption evidence is retained; sacrifice is unavailable until an approved retention/fence contract resolves it";

    for evidence in ["launch", "reservation", "input"] {
        let temp_dir = tempfile::tempdir()?;
        let conn = open_store(&temp_dir.path().join(format!("{evidence}.db")))?;
        let binding = execution_binding_fixture();
        let mut session = session_record("retained-session", "2026-04-27T06:00:00Z");
        session.status = "completed".to_string();
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;

        match evidence {
            "launch" => insert_launch_adoption(
                &conn,
                "launch-adoption",
                "retained-session",
                &request_adoption_fixture("launch-key", &binding.request_digest),
                &binding,
                "2026-04-27T06:01:00Z",
            )?,
            "reservation" => schema::migrate_historical_request_adoptions(&conn)?,
            "input" => insert_input_adoption(
                &conn,
                "input-adoption",
                "retained-session",
                &request_adoption_fixture("input-key", &digest_fixture('d')),
                &binding,
                "2026-04-27T06:01:00Z",
            )?,
            _ => unreachable!(),
        }

        let preflight_error = ensure_session_sacrificable(&conn, "retained-session")
            .expect_err("preflight must reject retained adoption evidence");
        assert!(preflight_error.is::<AdoptionRetentionError>());
        assert_eq!(preflight_error.to_string(), DENIAL);
        let error = sacrifice_session(&conn, "retained-session")
            .expect_err("retained adoption evidence must block sacrifice");
        assert!(error.is::<AdoptionRetentionError>());
        assert_eq!(error.to_string(), DENIAL);
        assert_eq!(
            format!("{:?}", error.root_cause()),
            "AdoptionRetentionError"
        );
        assert_eq!(
            get_session(&conn, "retained-session")?,
            Some(session),
            "{evidence} evidence must preserve the session"
        );
        assert_eq!(
            conn.query_row(
                "SELECT COUNT(*) FROM request_adoptions WHERE session_id = ?1",
                ["retained-session"],
                |row| row.get::<_, i64>(0),
            )?,
            1,
            "{evidence} evidence must remain retained"
        );
    }
    Ok(())
}

#[test]
fn foreign_key_blocks_concurrent_sacrifice_after_preflight() -> Result<()> {
    const DENIAL: &str = "session adoption evidence is retained; sacrifice is unavailable until an approved retention/fence contract resolves it";
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("race.db");
    let delete_conn = open_store(&path)?;
    let binding = execution_binding_fixture();
    let mut session = session_record("race-session", "2026-04-27T06:00:00Z");
    session.status = "completed".to_string();
    session.execution_binding = Some(binding.clone());
    insert_session(&delete_conn, &session)?;

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let insert_barrier = std::sync::Arc::clone(&barrier);
    let insert_path = path.clone();
    let insert_binding = binding.clone();
    let insert_handle = std::thread::spawn(move || -> Result<()> {
        let insert_conn = open_store(&insert_path)?;
        insert_barrier.wait();
        insert_launch_adoption(
            &insert_conn,
            "racing-adoption",
            "race-session",
            &request_adoption_fixture("racing-key", &insert_binding.request_digest),
            &insert_binding,
            "2026-04-27T06:01:00Z",
        )
    });

    let error =
        sacrifice_session_with_pre_delete_hook(&delete_conn, "race-session", || -> Result<()> {
            barrier.wait();
            insert_handle.join().expect("adoption insert thread")
        })
        .expect_err("the racing adoption must block the session delete");

    assert!(error.is::<AdoptionRetentionError>());
    assert_eq!(error.to_string(), DENIAL);
    assert_eq!(get_session(&delete_conn, "race-session")?, Some(session));
    assert_eq!(
        load_launch_adoption_for_session(&delete_conn, "race-session")?
            .expect("racing adoption must remain")
            .id,
        "racing-adoption"
    );
    Ok(())
}

#[test]
fn sacrifice_refuses_session_that_becomes_running_after_preflight() -> Result<()> {
    const DENIAL: &str = "session `race-session` is still running; do not sacrifice live work";
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("status-race.db");
    let delete_conn = open_store(&path)?;
    let mut session = session_record("race-session", "2026-04-27T06:00:00Z");
    session.status = "created".to_string();
    insert_session(&delete_conn, &session)?;
    insert_json_event(
        &delete_conn,
        "race-session",
        "output",
        &serde_json::json!({ "data": "keep me" }),
        "2026-04-27T06:01:00Z",
    )?;
    let status_conn = open_store(&path)?;

    let error = sacrifice_session_with_pre_delete_hook(&delete_conn, "race-session", || {
        update_session_status(
            &status_conn,
            "race-session",
            "running",
            None,
            "2026-04-27T06:02:00Z",
        )
    })
    .expect_err("a session that becomes running must survive sacrifice");

    assert_eq!(error.to_string(), DENIAL);
    let retained = get_session(&delete_conn, "race-session")?.expect("session retained");
    assert_eq!(retained.status, "running");
    assert_eq!(list_events(&delete_conn, "race-session")?.len(), 1);
    Ok(())
}

#[test]
fn unadopted_non_running_session_remains_sacrificable() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let mut session = session_record("session-1", "2026-04-27T06:00:00Z");
    session.status = "completed".to_string();
    insert_session(&conn, &session)?;

    sacrifice_session(&conn, "session-1")?;

    assert!(get_session(&conn, "session-1")?.is_none());
    Ok(())
}

#[test]
fn inserts_and_lists_events_for_session() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "input".to_string(),
            payload_json: r#"{"data":"hello"}"#.to_string(),
            created_at: "2026-04-27T06:01:00Z".to_string(),
        },
    )?;

    let events = list_events(&conn, "session-1")?;

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "input");
    assert_eq!(events[0].payload_json, r#"{"data":"hello"}"#);
    Ok(())
}

#[test]
fn inserts_json_event() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    let session = session_record("session-1", "2026-04-27T06:00:00Z");
    insert_session(&conn, &session)?;

    insert_json_event(
        &conn,
        "session-1",
        "patch_metadata",
        &serde_json::json!({"target":"openclaw"}),
        "2026-04-27T06:01:00Z",
    )?;

    let events = list_events(&conn, "session-1")?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "patch_metadata");
    assert!(events[0].payload_json.contains("openclaw"));
    assert!(events[0].seq > 0);
    Ok(())
}

#[test]
fn event_schema_adds_privacy_columns_to_existing_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("legacy.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_root TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    title TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE events (
                    id TEXT PRIMARY KEY NOT NULL,
                    session_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
        )?;
    }

    let conn = open_store(&path)?;
    let event_columns = table_columns(&conn, "events")?;
    let artifact_columns = table_columns(&conn, "sensitive_artifacts")?;

    assert!(event_columns.contains(&"redaction_status".to_string()));
    assert!(event_columns.contains(&"sensitive".to_string()));
    assert!(artifact_columns.contains(&"ciphertext".to_string()));
    assert!(artifact_columns.contains(&"nonce".to_string()));
    Ok(())
}

#[test]
fn event_insert_stores_redacted_payload_by_default() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    let fake = fake_openai_key();

    insert_json_event(
        &conn,
        "session-1",
        "input",
        &serde_json::json!({ "data": format!("token={fake}") }),
        "2026-04-27T06:01:00Z",
    )?;

    let (payload, status, sensitive): (String, String, i64) = conn.query_row(
        "SELECT payload_json, redaction_status, sensitive FROM events WHERE id IS NOT NULL",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert!(!payload.contains(&fake));
    assert!(payload.contains("[REDACTED]"));
    assert_eq!(status, "redacted");
    assert_eq!(sensitive, 1);
    Ok(())
}

#[test]
fn legacy_plaintext_rows_are_redacted_when_listed() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("legacy.db");
    let fake = fake_github_token();
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(
            "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_root TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    title TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                CREATE TABLE events (
                    id TEXT PRIMARY KEY NOT NULL,
                    session_id TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    payload_json TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
        )?;
        conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('session-1', '/repo', 'codex', 'Legacy', 'completed', '2026-04-27T06:00:00Z', '2026-04-27T06:00:00Z')",
                [],
            )?;
        conn.execute(
            "INSERT INTO events (id, session_id, kind, payload_json, created_at)
                 VALUES ('event-1', 'session-1', 'output', ?1, '2026-04-27T06:01:00Z')",
            params![
                serde_json::json!({ "data": format!("Authorization: Bearer {fake}") }).to_string()
            ],
        )?;
    }
    let conn = open_store(&path)?;

    let events = list_events(&conn, "session-1")?;

    assert_eq!(events.len(), 1);
    assert!(!events[0].payload_json.contains(&fake));
    assert!(events[0].payload_json.contains("[REDACTED]"));
    Ok(())
}

#[test]
fn raw_artifacts_are_encrypted_when_explicitly_enabled() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(
        temp_dir.path().join("privacy.toml"),
        "persist_raw_artifacts = true\nraw_artifact_retention_days = 7\n",
    )?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    let fake = fake_openai_key();
    let raw_payload = serde_json::json!({ "data": format!("secret {fake}") }).to_string();
    let record = EventRecord {
        seq: 0,
        id: "event-raw".to_string(),
        session_id: "session-1".to_string(),
        kind: "output".to_string(),
        payload_json: raw_payload.clone(),
        created_at: "2026-04-27T06:01:00Z".to_string(),
    };

    insert_event_with_privacy(&conn, temp_dir.path(), &record)?;

    let stored_payload: String = conn.query_row(
        "SELECT payload_json FROM events WHERE id = 'event-raw'",
        [],
        |row| row.get(0),
    )?;
    assert!(!stored_payload.contains(&fake));
    let artifact =
        get_sensitive_artifact(&conn, "session-1", "event-raw")?.expect("artifact should exist");
    assert_ne!(artifact.ciphertext, raw_payload.as_bytes());
    let decrypted = crate::encrypted_artifacts::SensitiveArtifactStore::load(temp_dir.path())?
        .decrypt(
            "session-1",
            "event-raw",
            "output",
            &artifact_payload(&artifact),
        )?;
    assert_eq!(String::from_utf8(decrypted)?, raw_payload);
    Ok(())
}
