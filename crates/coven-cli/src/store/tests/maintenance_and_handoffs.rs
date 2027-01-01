use super::*;

#[test]
fn raw_artifact_zero_day_retention_uses_the_one_day_minimum() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(
        temp_dir.path().join("privacy.toml"),
        "persist_raw_artifacts = true\nraw_artifact_retention_days = 0\n",
    )?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    let fake = fake_openai_key();
    let record = EventRecord {
        seq: 0,
        id: "event-zero-retention".to_string(),
        session_id: "session-1".to_string(),
        kind: "output".to_string(),
        payload_json: serde_json::json!({ "data": format!("secret {fake}") }).to_string(),
        created_at: "2026-04-27T06:01:00Z".to_string(),
    };

    insert_event_with_privacy(&conn, temp_dir.path(), &record)?;

    let artifact = get_sensitive_artifact(&conn, "session-1", "event-zero-retention")?
        .expect("artifact should use the minimum retention instead of expiring immediately");
    assert_eq!(artifact.expires_at, "2026-04-28T06:01:00.000000000Z");
    Ok(())
}

#[test]
fn raw_artifact_key_failure_keeps_redacted_event_only() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(
        temp_dir.path().join("privacy.toml"),
        "persist_raw_artifacts = true\n",
    )?;
    let keys = temp_dir.path().join("keys");
    std::fs::create_dir_all(&keys)?;
    std::fs::write(keys.join("session-artifacts.key"), "invalid-key-material")?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    let fake = fake_openai_key();
    let record = EventRecord {
        seq: 0,
        id: "event-fail".to_string(),
        session_id: "session-1".to_string(),
        kind: "input".to_string(),
        payload_json: serde_json::json!({ "data": format!("secret {fake}") }).to_string(),
        created_at: "2026-04-27T06:01:00Z".to_string(),
    };

    insert_event_with_privacy(&conn, temp_dir.path(), &record)?;

    let (payload, status): (String, String) = conn.query_row(
        "SELECT payload_json, redaction_status FROM events WHERE id = 'event-fail'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert!(!payload.contains(&fake));
    assert_eq!(status, "redacted_raw_unavailable");
    assert_eq!(count_sensitive_artifacts(&conn)?, 0);
    Ok(())
}

#[test]
fn raw_artifact_unrepresentable_retention_keeps_redacted_event_only() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    std::fs::write(
        temp_dir.path().join("privacy.toml"),
        "persist_raw_artifacts = true\nraw_artifact_retention_days = 100000000\n",
    )?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    let fake = fake_openai_key();
    let record = EventRecord {
        seq: 0,
        id: "event-overflow".to_string(),
        session_id: "session-1".to_string(),
        kind: "input".to_string(),
        payload_json: serde_json::json!({ "data": format!("secret {fake}") }).to_string(),
        created_at: "2026-04-27T06:01:00Z".to_string(),
    };

    insert_event_with_privacy(&conn, temp_dir.path(), &record)?;

    let (payload, status): (String, String) = conn.query_row(
        "SELECT payload_json, redaction_status FROM events WHERE id = 'event-overflow'",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert!(!payload.contains(&fake));
    assert_eq!(status, "redacted_raw_unavailable");
    assert_eq!(count_sensitive_artifacts(&conn)?, 0);
    Ok(())
}

#[test]
fn pruning_removes_expired_artifacts_and_old_events() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    for (id, created_at) in [
        ("old-event", "2026-04-01T00:00:00Z"),
        ("fresh-event", "2026-04-26T00:00:00Z"),
    ] {
        insert_event(
            &conn,
            &EventRecord {
                seq: 0,
                id: id.to_string(),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: serde_json::json!({ "data": id }).to_string(),
                created_at: created_at.to_string(),
            },
        )?;
    }
    insert_sensitive_artifact(
        &conn,
        &SensitiveArtifactRecord {
            id: "expired".to_string(),
            session_id: "session-1".to_string(),
            event_id: "old-event".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![1, 2, 3],
            created_at: "2026-04-01T00:00:00Z".to_string(),
            expires_at: "2026-04-08T00:00:00Z".to_string(),
        },
    )?;

    let pruned_artifacts =
        prune_sensitive_artifacts(&conn, "2026-05-01T00:00:00Z", "2026-04-24T00:00:00Z")?;
    let cutoff = retention_cutoff("2026-05-01T00:00:00Z", 7)?;
    let pruned_events = prune_events_older_than(&conn, &cutoff)?;

    assert_eq!(pruned_artifacts, 1);
    assert_eq!(pruned_events, 1);
    let events = list_events(&conn, "session-1")?;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].payload_json, r#"{"data":"fresh-event"}"#);
    Ok(())
}

#[test]
fn bounded_event_pruning_keeps_fts_consistent_across_an_interruption() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let path = temp_dir.path().join("coven.db");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    for id in ["old-one", "old-two", "old-three"] {
        insert_event(
            &conn,
            &EventRecord {
                seq: 0,
                id: id.to_string(),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: serde_json::json!({ "data": id }).to_string(),
                created_at: "2026-04-01T00:00:00Z".to_string(),
            },
        )?;
    }

    // Model a process interruption after the DELETE starts but before its
    // transaction commits. Dropping the transaction must restore both the
    // events table and the FTS trigger side effects.
    {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM events WHERE rowid IN (
                    SELECT rowid FROM events WHERE created_at < ?1 LIMIT 1
                 )",
            ["2026-04-15T00:00:00Z"],
        )?;
    }
    assert_eq!(search_events(&conn, "old-one")?.len(), 1);

    let pruned = prune_events_older_than_bounded(&conn, "2026-04-15T00:00:00Z", 2)?;
    assert_eq!(pruned, 2);
    assert_eq!(list_events(&conn, "session-1")?.len(), 1);
    assert_eq!(search_events(&conn, "old-one")?.len(), 0);
    assert_eq!(pragma_integrity_check(&conn)?, vec!["ok"]);
    Ok(())
}

#[test]
fn scheduled_maintenance_prunes_retention_without_vacuuming() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "expired".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"expired"}"#.to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        },
    )?;
    drop(conn);

    let report = run_scheduled_maintenance_with_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_WARN_FREE_DISK_BYTES,
    )?;
    assert_eq!(report.events_pruned, 1);
    assert!(!report.checkpoint_ran);
    assert!(!report.blocked_by_free_disk);

    let health = storage_health(home, None)?;
    assert_eq!(
        health.last_prune_at.as_deref(),
        Some("2026-04-27T06:00:00Z")
    );
    assert_eq!(health.oldest_retained_event_at, None);
    assert_eq!(health.writer_backlog_events, 0);
    assert_eq!(health.writer_backlog_bytes, 0);
    Ok(())
}

#[test]
fn scheduled_maintenance_honors_configured_event_retention() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "configured-expired".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"expired"}"#.to_string(),
            created_at: "2026-04-25T00:00:00Z".to_string(),
        },
    )?;
    drop(conn);

    let config = PrivacyConfig {
        persist_raw_artifacts: false,
        raw_artifact_retention_days: 7,
        log_retention_days: 1,
        extra_patterns: Vec::new(),
    };
    let report = run_scheduled_maintenance_with_config_and_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        &config,
    )?;

    assert_eq!(report.events_pruned, 1);
    let conn = open_store(&path)?;
    assert!(list_events(&conn, "session-1")?.is_empty());
    Ok(())
}

#[test]
fn scheduled_maintenance_unrepresentable_retention_preserves_existing_rows() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "retained-event".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"retain me"}"#.to_string(),
            created_at: "2026-04-25T00:00:00Z".to_string(),
        },
    )?;
    drop(conn);
    let config = PrivacyConfig {
        persist_raw_artifacts: false,
        raw_artifact_retention_days: 7,
        log_retention_days: u64::MAX,
        extra_patterns: Vec::new(),
    };

    run_scheduled_maintenance_with_config_and_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        &config,
    )
    .expect_err("unrepresentable retention must fail closed");

    let conn = open_store(&path)?;
    assert_eq!(list_events(&conn, "session-1")?.len(), 1);
    Ok(())
}

#[test]
fn scheduled_maintenance_unrepresentable_retention_does_not_create_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let config = PrivacyConfig {
        persist_raw_artifacts: false,
        raw_artifact_retention_days: u64::MAX,
        log_retention_days: 30,
        extra_patterns: Vec::new(),
    };

    run_scheduled_maintenance_with_config_and_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        &config,
    )
    .expect_err("unrepresentable retention must fail before opening the store");

    assert!(!home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn scheduled_maintenance_invalid_timestamp_does_not_create_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();

    run_scheduled_maintenance_with_config_and_free_disk(
        home,
        "not-a-timestamp",
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        &PrivacyConfig::default(),
    )
    .expect_err("invalid maintenance timestamps must fail before opening the store");

    assert!(!home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn scheduled_maintenance_timestamp_range_overflow_does_not_create_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let config = PrivacyConfig {
        persist_raw_artifacts: false,
        raw_artifact_retention_days: 7,
        log_retention_days: 100_000_000,
        extra_patterns: Vec::new(),
    };

    run_scheduled_maintenance_with_config_and_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        &config,
    )
    .expect_err("timestamp range overflow must fail before opening the store");

    assert!(!home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn scheduled_maintenance_below_watermark_does_not_open_or_write_the_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();

    let report = run_scheduled_maintenance_with_free_disk(
        home,
        "2026-04-27T06:00:00Z",
        MAINTENANCE_MIN_FREE_DISK_BYTES - 1,
    )?;

    assert!(report.blocked_by_free_disk);
    assert_eq!(report.events_pruned, 0);
    assert_eq!(report.raw_artifacts_pruned, 0);
    assert!(
        !home.join("coven.sqlite3").exists(),
        "the safety path must not create a database or WAL writes"
    );
    Ok(())
}

#[test]
fn scheduled_maintenance_with_malformed_privacy_config_returns_err_and_preserves_rows() -> Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "prunable-event".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"expired"}"#.to_string(),
            created_at: "2026-04-25T00:00:00Z".to_string(),
        },
    )?;
    drop(conn);
    std::fs::write(
        home.join("privacy.toml"),
        "log_retention_days = \"broken\"\n",
    )?;

    let error = run_scheduled_maintenance(home, "2026-04-27T06:00:00Z")
        .expect_err("malformed privacy config must fail closed");

    assert!(error.to_string().contains("privacy"));
    let conn = open_store(&path)?;
    assert_eq!(list_events(&conn, "session-1")?.len(), 1);
    Ok(())
}

#[test]
fn storage_health_below_watermark_does_not_create_missing_store_and_returns_critical() -> Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    std::fs::write(
        home.join("privacy.toml"),
        "log_retention_days = \"broken\"\n",
    )?;
    let writer = crate::event_writer::EventWriterHealth {
        state: "pressured".to_string(),
        queued_events: 7,
        queued_bytes: 8192,
        capacity_bytes: 2 * 1024 * 1024,
        dropped_output_events: 1,
        dropped_output_bytes: 512,
        connection_opens: 1,
        transactions: 3,
        committed_events: 12,
        last_error: None,
    };

    let health =
        storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES - 1, Some(&writer))?;

    assert_eq!(health.status, "critical");
    assert!(health.maintenance_blocked);
    assert_eq!(health.database_bytes, 0);
    assert_eq!(health.wal_bytes, 0);
    assert_eq!(health.writer_backlog_events, 7);
    assert_eq!(health.writer_backlog_bytes, 8192);
    assert_eq!(health.free_disk_bytes, MAINTENANCE_MIN_FREE_DISK_BYTES - 1);
    assert!(health.oldest_retained_event_at.is_none());
    assert!(health.last_prune_at.is_none());
    assert!(health.last_checkpoint_at.is_none());
    assert!(health.last_maintenance_error.is_none());
    assert!(!home.join("coven.sqlite3").exists());
    Ok(())
}

fn storage_health_after_sampling_free_disk_for_test(
    coven_home: &Path,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> StorageHealth {
    storage_health_with_free_disk_or_unavailable(coven_home, free_disk_bytes, event_writer)
}

#[test]
fn storage_health_fallback_with_known_healthy_free_disk_is_degraded_without_blocking() -> Result<()>
{
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let store_path = home.join("coven.sqlite3");
    open_store(&store_path)?;
    let expected_database_bytes = std::fs::metadata(&store_path)?.len();
    let wal_path = wal_path(&store_path);
    std::fs::write(&wal_path, b"wal")?;
    std::fs::write(
        home.join("privacy.toml"),
        "log_retention_days = \"broken\"\n",
    )?;
    let writer = crate::event_writer::EventWriterHealth {
        state: "pressured".to_string(),
        queued_events: 7,
        queued_bytes: 8192,
        capacity_bytes: 2 * 1024 * 1024,
        dropped_output_events: 1,
        dropped_output_bytes: 512,
        connection_opens: 1,
        transactions: 3,
        committed_events: 12,
        last_error: None,
    };

    let health = storage_health_after_sampling_free_disk_for_test(
        home,
        MAINTENANCE_MIN_FREE_DISK_BYTES,
        Some(&writer),
    );

    assert_eq!(health.status, "degraded");
    assert_eq!(health.database_bytes, expected_database_bytes);
    assert_eq!(health.wal_bytes, 3);
    assert_eq!(health.free_disk_bytes, MAINTENANCE_MIN_FREE_DISK_BYTES);
    assert!(!health.maintenance_blocked);
    assert_eq!(health.writer_backlog_events, 7);
    assert_eq!(health.writer_backlog_bytes, 8192);
    assert_eq!(
        health.last_maintenance_error.as_deref(),
        Some("storage health unavailable")
    );
    Ok(())
}

#[test]
fn storage_health_above_watermark_errors_for_missing_store_without_creation() {
    let temp_dir = tempfile::tempdir().expect("temp dir");
    let home = temp_dir.path();

    let error = storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES, None)
        .expect_err("missing store above the watermark must be unavailable");

    assert!(error.to_string().contains("store"));
    assert!(!home.join("coven.sqlite3").exists());
}

#[test]
fn storage_health_above_watermark_returns_err_for_malformed_privacy_config() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    open_store(&home.join("coven.sqlite3"))?;
    std::fs::write(
        home.join("privacy.toml"),
        "log_retention_days = \"broken\"\n",
    )?;

    let error = storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES, None)
        .expect_err("malformed privacy config must fail closed above the watermark");

    assert!(error.to_string().contains("privacy"));
    Ok(())
}

#[test]
fn cached_storage_health_clears_recovered_disk_and_wal_status() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    open_store(&home.join("coven.sqlite3"))?;
    storage_health_snapshots().write().unwrap().insert(
        home.to_path_buf(),
        StorageHealthSnapshot {
            health: StorageHealth {
                status: "critical".to_string(),
                database_bytes: 1,
                wal_bytes: MAINTENANCE_CHECKPOINT_WAL_BYTES,
                oldest_retained_event_at: None,
                last_prune_at: None,
                prune_age_seconds: None,
                last_checkpoint_at: None,
                checkpoint_age_seconds: None,
                writer_backlog_events: 0,
                writer_backlog_bytes: 0,
                free_disk_bytes: MAINTENANCE_MIN_FREE_DISK_BYTES - 1,
                maintenance_blocked: true,
                last_maintenance_error: None,
            },
            retention_lagging: false,
            degraded: false,
        },
    );

    let health =
        cached_storage_health_with_free_disk(home, MAINTENANCE_WARN_FREE_DISK_BYTES, None)?;

    assert_eq!(health.wal_bytes, 0);
    assert!(!health.maintenance_blocked);
    assert_eq!(health.status, "ok");
    Ok(())
}

#[test]
fn critical_low_disk_outranks_a_degraded_snapshot_until_disk_recovers() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let conn = open_store(&home.join("coven.sqlite3"))?;
    refresh_storage_health_snapshot_from_connection_with_free_disk(
        home,
        &conn,
        MAINTENANCE_WARN_FREE_DISK_BYTES,
        None,
    )?;
    mark_storage_health_snapshot_maintenance_failure(
        home,
        Some(MAINTENANCE_WARN_FREE_DISK_BYTES),
        None,
    )?;

    let degraded =
        cached_storage_health_with_free_disk(home, MAINTENANCE_WARN_FREE_DISK_BYTES, None)?;
    assert_eq!(degraded.status, "degraded");
    assert!(!degraded.maintenance_blocked);
    assert_eq!(
        degraded.last_maintenance_error.as_deref(),
        Some(MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE)
    );

    let critical =
        cached_storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES - 1, None)?;
    assert_eq!(critical.status, "critical");
    assert!(critical.maintenance_blocked);
    assert_eq!(
        critical.last_maintenance_error.as_deref(),
        Some(MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE)
    );

    let recovered =
        cached_storage_health_with_free_disk(home, MAINTENANCE_WARN_FREE_DISK_BYTES, None)?;
    assert_eq!(recovered.status, "degraded");
    assert!(!recovered.maintenance_blocked);
    assert_eq!(
        recovered.last_maintenance_error.as_deref(),
        Some(MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE)
    );
    Ok(())
}

#[test]
fn low_disk_refresh_retains_prior_lag_and_error_causes() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2010-01-01T00:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "ancient".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"ancient"}"#.to_string(),
            created_at: "2010-01-01T00:00:00Z".to_string(),
        },
    )?;
    record_maintenance_error(home, "failed to read /private/home");

    refresh_storage_health_snapshot_from_connection_with_free_disk(
        home,
        &conn,
        MAINTENANCE_WARN_FREE_DISK_BYTES,
        None,
    )?;
    let before =
        cached_storage_health_with_free_disk(home, MAINTENANCE_WARN_FREE_DISK_BYTES, None)?;
    assert_eq!(before.status, "warning");
    assert_eq!(
        before.oldest_retained_event_at.as_deref(),
        Some("2010-01-01T00:00:00Z")
    );
    assert_eq!(
        before.last_maintenance_error.as_deref(),
        Some(MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE)
    );

    refresh_storage_health_snapshot_from_connection_with_free_disk(
        home,
        &conn,
        MAINTENANCE_MIN_FREE_DISK_BYTES - 1,
        None,
    )?;
    let recovered =
        cached_storage_health_with_free_disk(home, MAINTENANCE_WARN_FREE_DISK_BYTES, None)?;

    assert_eq!(recovered.status, "warning");
    assert_eq!(
        recovered.oldest_retained_event_at,
        before.oldest_retained_event_at
    );
    assert_eq!(
        recovered.last_maintenance_error,
        before.last_maintenance_error
    );
    Ok(())
}

#[test]
fn storage_health_unrepresentable_retention_does_not_open_missing_store() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    std::fs::write(
        home.join("privacy.toml"),
        "log_retention_days = 9223372036854775807\n",
    )?;

    let error = storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES, None)
        .expect_err("unrepresentable retention must fail before opening the store");

    assert!(error.to_string().contains("retention"));
    assert!(!home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn unavailable_storage_health_without_known_free_disk_preserves_backlog_without_blocking(
) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let writer = crate::event_writer::EventWriterHealth {
        state: "pressured".to_string(),
        queued_events: 7,
        queued_bytes: 8192,
        capacity_bytes: 2 * 1024 * 1024,
        dropped_output_events: 1,
        dropped_output_bytes: 512,
        connection_opens: 1,
        transactions: 3,
        committed_events: 12,
        last_error: None,
    };

    let health = unavailable_storage_health(temp_dir.path(), "boom", None, Some(&writer));

    assert_eq!(health.status, "degraded");
    assert_eq!(health.free_disk_bytes, 0);
    assert!(!health.maintenance_blocked);
    assert_eq!(health.writer_backlog_events, 7);
    assert_eq!(health.writer_backlog_bytes, 8192);
    assert_eq!(
        health.last_maintenance_error.as_deref(),
        Some("storage health unavailable")
    );
    Ok(())
}

#[test]
fn thirty_day_synthetic_workload_converges_to_a_stable_store_size() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-01-01T00:00:00Z"))?;
    drop(conn);

    let payload = "x".repeat(2_048);
    let mut pages_at_steady_state = None;
    let start = crate::timestamp::parse_rfc3339("2026-01-01T00:00:00Z")?;
    for day in 0..65 {
        let created_at = (start + jiff::SignedDuration::from_hours(day * 24)).nanos_z();
        let conn = open_store(&path)?;
        insert_event(
            &conn,
            &EventRecord {
                seq: 0,
                id: format!("event-{day}"),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: serde_json::json!({ "data": payload }).to_string(),
                created_at: created_at.clone(),
            },
        )?;
        drop(conn);
        run_scheduled_maintenance_with_free_disk(
            home,
            &created_at,
            MAINTENANCE_WARN_FREE_DISK_BYTES,
        )?;

        if day == 45 {
            let conn = open_store(&path)?;
            pages_at_steady_state =
                Some(conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))?);
        }
    }

    let conn = open_store(&path)?;
    let retained: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
    let final_pages: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))?;
    assert!(
        retained <= 31,
        "retention must bound a daily 30-day workload"
    );
    assert!(
        final_pages <= pages_at_steady_state.expect("steady-state sample") + 2,
        "page count should converge once expiration matches ingestion"
    );
    Ok(())
}

#[test]
fn scheduled_maintenance_catches_up_after_backlog() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-01-01T00:00:00Z"))?;
    for day in 0..1200 {
        insert_event(
            &conn,
            &EventRecord {
                seq: 0,
                id: format!("event-{day}"),
                session_id: "session-1".to_string(),
                kind: "output".to_string(),
                payload_json: serde_json::json!({ "data": day }).to_string(),
                created_at: "2025-01-01T00:00:00Z".to_string(),
            },
        )?;
    }
    drop(conn);

    let report = run_scheduled_maintenance_with_free_disk(
        home,
        "2026-01-31T00:00:00Z",
        MAINTENANCE_WARN_FREE_DISK_BYTES,
    )?;
    assert!(
        report.events_pruned > MAINTENANCE_EVENT_BATCH_SIZE as usize,
        "single tick should advance through multiple bounded maintenance batches"
    );

    let conn = open_store(&path)?;
    let retained: i64 = conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))?;
    assert_eq!(retained, 0);
    Ok(())
}

#[test]
fn storage_health_flags_stale_retention() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    let path = home.join("coven.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2010-01-01T00:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "ancient".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"ancient"}"#.to_string(),
            created_at: "2010-01-01T00:00:00Z".to_string(),
        },
    )?;

    let health = storage_health(home, None)?;
    assert_eq!(
        health.oldest_retained_event_at.as_deref(),
        Some("2010-01-01T00:00:00Z")
    );
    assert_ne!(health.status, "ok");
    Ok(())
}

#[test]
fn storage_health_uses_live_writer_backlog() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    open_store(&home.join("coven.sqlite3"))?;
    let writer = crate::event_writer::EventWriterHealth {
        state: "pressured".to_string(),
        queued_events: 7,
        queued_bytes: 8192,
        capacity_bytes: 2 * 1024 * 1024,
        dropped_output_events: 1,
        dropped_output_bytes: 512,
        connection_opens: 1,
        transactions: 3,
        committed_events: 12,
        last_error: None,
    };

    let health = storage_health(home, Some(&writer))?;

    assert_eq!(health.writer_backlog_events, 7);
    assert_eq!(health.writer_backlog_bytes, 8192);
    Ok(())
}

#[test]
fn storage_health_sanitizes_persisted_maintenance_errors() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let home = temp_dir.path();
    open_store(&home.join("coven.sqlite3"))?;

    let path_bearing_error = "store maintenance pass failed: failed to read /private/home";
    record_maintenance_error(home, path_bearing_error);

    let health = storage_health_with_free_disk(home, MAINTENANCE_MIN_FREE_DISK_BYTES, None)?;

    assert_eq!(
        health.last_maintenance_error.as_deref(),
        Some(MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE)
    );
    assert_ne!(
        health.last_maintenance_error.as_deref(),
        Some(path_bearing_error)
    );
    Ok(())
}

#[test]
fn pruning_sensitive_artifacts_honors_expires_at_and_created_at_cutoff() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: serde_json::json!({ "data": "old raw payload" }).to_string(),
            created_at: "2026-04-20T00:00:00Z".to_string(),
        },
    )?;
    insert_sensitive_artifact(
        &conn,
        &SensitiveArtifactRecord {
            id: "older-than-override".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![1, 2, 3],
            created_at: "2026-04-20T00:00:00Z".to_string(),
            expires_at: "2026-05-04T00:00:00Z".to_string(),
        },
    )?;
    insert_sensitive_artifact(
        &conn,
        &SensitiveArtifactRecord {
            id: "expired-by-record".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![4, 5, 6],
            created_at: "2026-04-26T00:00:00Z".to_string(),
            expires_at: "2026-04-26T12:00:00Z".to_string(),
        },
    )?;

    let cutoff = retention_cutoff("2026-04-27T00:00:00Z", 1)?;

    assert_eq!(
        count_prunable_sensitive_artifacts(&conn, "2026-04-27T00:00:00Z", &cutoff)?,
        2
    );
    assert_eq!(
        prune_sensitive_artifacts(&conn, "2026-04-27T00:00:00Z", &cutoff)?,
        2
    );
    assert_eq!(count_sensitive_artifacts(&conn)?, 0);
    Ok(())
}

#[test]
fn bounded_sensitive_artifact_pruning_respects_total_limit_and_converges() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: serde_json::json!({ "data": "raw payload" }).to_string(),
            created_at: "2026-04-20T00:00:00Z".to_string(),
        },
    )?;

    for record in [
        SensitiveArtifactRecord {
            id: "expired-only".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![1, 2, 3],
            created_at: "2026-04-26T12:00:00Z".to_string(),
            expires_at: "2026-04-26T18:00:00Z".to_string(),
        },
        SensitiveArtifactRecord {
            id: "age-only".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![4, 5, 6],
            created_at: "2026-04-20T00:00:00Z".to_string(),
            expires_at: "2026-05-20T00:00:00Z".to_string(),
        },
        SensitiveArtifactRecord {
            id: "expired-and-aged-1".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![7, 8, 9],
            created_at: "2026-04-18T00:00:00Z".to_string(),
            expires_at: "2026-04-19T00:00:00Z".to_string(),
        },
        SensitiveArtifactRecord {
            id: "expired-and-aged-2".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![10, 11, 12],
            created_at: "2026-04-17T00:00:00Z".to_string(),
            expires_at: "2026-04-18T00:00:00Z".to_string(),
        },
        SensitiveArtifactRecord {
            id: "fresh".to_string(),
            session_id: "session-1".to_string(),
            event_id: "event-1".to_string(),
            kind: "output".to_string(),
            nonce: vec![0; 24],
            ciphertext: vec![13, 14, 15],
            created_at: "2026-04-27T00:00:00Z".to_string(),
            expires_at: "2026-05-27T00:00:00Z".to_string(),
        },
    ] {
        insert_sensitive_artifact(&conn, &record)?;
    }

    let now = "2026-04-27T00:00:00Z";
    let cutoff = retention_cutoff(now, 1)?;
    assert_eq!(count_prunable_sensitive_artifacts(&conn, now, &cutoff)?, 4);

    let first_pruned = prune_sensitive_artifacts_bounded(&conn, now, &cutoff, 2)?;
    assert_eq!(first_pruned, 2);
    assert_eq!(count_sensitive_artifacts(&conn)?, 3);
    assert_eq!(count_prunable_sensitive_artifacts(&conn, now, &cutoff)?, 2);

    let second_pruned = prune_sensitive_artifacts_bounded(&conn, now, &cutoff, 2)?;
    assert_eq!(second_pruned, 2);
    assert_eq!(count_sensitive_artifacts(&conn)?, 1);
    assert_eq!(count_prunable_sensitive_artifacts(&conn, now, &cutoff)?, 0);

    let third_pruned = prune_sensitive_artifacts_bounded(&conn, now, &cutoff, 2)?;
    assert_eq!(third_pruned, 0);
    assert!(get_sensitive_artifact(&conn, "session-1", "fresh")?.is_some());
    assert_eq!(pragma_integrity_check(&conn)?, vec!["ok"]);
    Ok(())
}

fn explain_query_plan<P: rusqlite::Params>(
    conn: &Connection,
    sql: &str,
    params: P,
) -> Result<Vec<String>> {
    let explain_sql = format!("EXPLAIN QUERY PLAN {sql}");
    let mut stmt = conn
        .prepare(&explain_sql)
        .with_context(|| format!("failed to prepare query plan for {sql}"))?;
    let rows = stmt
        .query_map(params, |row| row.get::<_, String>(3))
        .context("failed to run query plan")?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read query plan")
}

#[test]
fn bounded_sensitive_artifact_prune_queries_use_supporting_indexes() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;

    let expiry_plan = explain_query_plan(
        &conn,
        BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_EXPIRY_SQL,
        params!["2026-04-27T00:00:00Z", 2],
    )?;
    let retention_plan = explain_query_plan(
        &conn,
        BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_CREATED_AT_SQL,
        params!["2026-04-26T00:00:00Z", 2],
    )?;

    for (plan, expected_index) in [
        (&expiry_plan, "idx_sensitive_artifacts_expires_at"),
        (&retention_plan, "idx_sensitive_artifacts_created_at"),
    ] {
        assert!(
            plan.iter().any(|detail| detail.contains(expected_index)),
            "expected {expected_index} in query plan: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("SCAN sensitive_artifacts")),
            "unexpected full table scan: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.contains("USE TEMP B-TREE FOR ORDER BY")),
            "unexpected temp b-tree sort: {plan:?}"
        );
    }

    Ok(())
}

#[test]
fn keyset_event_tail_and_session_queries_use_supporting_indexes_without_temp_sort() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;

    let event_tail_plan = explain_query_plan(
        &conn,
        &events_list_sql(true, true),
        params!["session-1", 10_i64, 50_i64],
    )?;
    let event_all_plan =
        explain_query_plan(&conn, &events_list_sql(false, false), params!["session-1"])?;
    for plan in [&event_tail_plan, &event_all_plan] {
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_events_session_id")),
            "expected idx_events_session_id in query plan: {plan:?}"
        );
        assert!(
            !plan.iter().any(|detail| detail.contains("USE TEMP B-TREE")),
            "unexpected temp b-tree sort in event query plan: {plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|detail| detail.starts_with("SCAN events") && !detail.contains("INDEX")),
            "unexpected full table scan in event query plan: {plan:?}"
        );
    }
    assert!(
        event_tail_plan
            .iter()
            .any(|detail| detail.contains("rowid>?")),
        "expected rowid range seek in event tail query plan: {event_tail_plan:?}"
    );

    let active_first_plan = explain_query_plan(
        &conn,
        &session_page_sql(false, false),
        params!["", "", 101_i64],
    )?;
    let active_cursor_plan = explain_query_plan(
        &conn,
        &session_page_sql(false, true),
        params!["2026-04-27T08:00:00Z", "session-1", 101_i64],
    )?;
    for plan in [&active_first_plan, &active_cursor_plan] {
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_sessions_active_created_at_id")),
            "expected idx_sessions_active_created_at_id in query plan: {plan:?}"
        );
        assert!(
            !plan.iter().any(|detail| detail.contains("USE TEMP B-TREE")),
            "unexpected temp b-tree sort in active session page plan: {plan:?}"
        );
    }

    let all_first_plan = explain_query_plan(
        &conn,
        &session_page_sql(true, false),
        params!["", "", 101_i64],
    )?;
    let all_cursor_plan = explain_query_plan(
        &conn,
        &session_page_sql(true, true),
        params!["2026-04-27T08:00:00Z", "session-1", 101_i64],
    )?;
    for plan in [&all_first_plan, &all_cursor_plan] {
        assert!(
            plan.iter()
                .any(|detail| detail.contains("idx_sessions_created_at_id")),
            "expected idx_sessions_created_at_id in query plan: {plan:?}"
        );
        assert!(
            !plan.iter().any(|detail| detail.contains("USE TEMP B-TREE")),
            "unexpected temp b-tree sort in all-sessions page plan: {plan:?}"
        );
    }

    let overview_sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE archived_at IS NULL");
    let overview_plan = explain_query_plan(&conn, &overview_sql, [])?;
    assert!(
        overview_plan
            .iter()
            .any(|detail| detail.contains("idx_sessions_active_created_at_id")),
        "expected idx_sessions_active_created_at_id in overview query plan: {overview_plan:?}"
    );

    Ok(())
}

#[test]
fn legacy_store_migration_adds_keyset_indexes_after_archived_at_column() -> Result<()> {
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
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type = 'index'")?;
    let indexes: HashSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    for expected in [
        "idx_events_session_id",
        "idx_sessions_created_at_id",
        "idx_sessions_active_created_at_id",
    ] {
        assert!(
            indexes.contains(expected),
            "expected migrated index {expected}; got {indexes:?}"
        );
    }
    Ok(())
}

#[test]
fn events_have_monotonic_seq_fields() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;

    for i in 1..=3 {
        insert_json_event(
            &conn,
            "session-1",
            "output",
            &serde_json::json!({ "data": format!("line {i}") }),
            "2026-04-27T06:01:00Z",
        )?;
    }

    let events = list_events(&conn, "session-1")?;
    assert_eq!(events.len(), 3);
    assert!(events[0].seq > 0);
    assert!(events[1].seq > events[0].seq);
    assert!(events[2].seq > events[1].seq);
    Ok(())
}

#[test]
fn latest_event_seq_returns_zero_for_empty_and_last_rowid_for_session() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;

    assert_eq!(latest_event_seq(&conn, "session-1")?, 0);

    for i in 1..=3 {
        insert_json_event(
            &conn,
            "session-1",
            "output",
            &serde_json::json!({ "data": format!("line {i}") }),
            "2026-04-27T06:01:00Z",
        )?;
    }

    assert_eq!(
        latest_event_seq(&conn, "session-1")?,
        list_events(&conn, "session-1")?[2].seq
    );
    Ok(())
}

#[test]
fn unresolved_handoff_events_are_not_pruned() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let mut conn = open_store(&temp_dir.path().join("coven.db"))?;
    let now = "2026-04-27T06:00:00Z";
    let cutoff = "2026-04-15T00:00:00Z";
    insert_session(&conn, &session_record("session-1", now))?;
    insert_json_event(
        &conn,
        "session-1",
        "output",
        &serde_json::json!({ "data": "old handoff event" }),
        "2026-04-01T00:00:00Z",
    )?;
    let offered = create_handoff(&mut conn, "handoff-1", "session-1", "{}", "{}", now)?;
    assert_eq!(offered.event_cursor, latest_event_seq(&conn, "session-1")?);
    assert_eq!(count_events_older_than(&conn, cutoff)?, 0);
    assert_eq!(prune_events_older_than(&conn, cutoff)?, 0);
    assert_eq!(prune_events_older_than_bounded(&conn, cutoff, 1)?, 0);

    claim_handoff(
        &mut conn,
        &offered.id,
        offered.generation,
        "device:phone-1",
        "claim-1",
        now,
    )?;
    assert_eq!(count_events_older_than(&conn, cutoff)?, 0);
    assert_eq!(prune_events_older_than(&conn, cutoff)?, 0);
    assert_eq!(prune_events_older_than_bounded(&conn, cutoff, 1)?, 0);

    let acknowledged = acknowledge_handoff(&mut conn, &offered.id, "device:phone-1", now)?;
    assert_eq!(count_events_older_than(&conn, cutoff)?, 1);
    assert_eq!(prune_events_older_than(&conn, cutoff)?, 1);
    assert!(list_events(&conn, "session-1")?.is_empty());

    assert_eq!(
        acknowledge_handoff(&mut conn, &offered.id, "device:phone-1", now)?,
        acknowledged
    );
    assert_eq!(
        claim_handoff(
            &mut conn,
            &offered.id,
            offered.generation,
            "device:phone-1",
            "claim-1",
            now,
        )?,
        acknowledged
    );
    Ok(())
}

#[test]
fn handoff_transition_rejects_missing_cursor() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let mut conn = open_store(&temp_dir.path().join("coven.db"))?;
    let now = "2026-04-27T06:00:00Z";
    insert_session(&conn, &session_record("session-1", now))?;
    insert_json_event(
        &conn,
        "session-1",
        "output",
        &serde_json::json!({ "data": "handoff event" }),
        now,
    )?;
    let invalid_offered =
        create_handoff(&mut conn, "handoff-missing", "session-1", "{}", "{}", now)?;
    let latest_cursor = latest_event_seq(&conn, "session-1")?;
    conn.execute(
        "UPDATE session_handoffs SET event_cursor = ?2 WHERE id = ?1",
        params![invalid_offered.id, latest_cursor + 1],
    )?;
    let error = claim_handoff(
        &mut conn,
        &invalid_offered.id,
        invalid_offered.generation,
        "device:phone-1",
        "claim-1",
        now,
    )
    .expect_err("claim must reject a missing handoff cursor");
    assert_eq!(error.to_string(), "transcript_diverged");
    assert_eq!(
        get_handoff(&conn, &invalid_offered.id)?.unwrap().state,
        "offered"
    );

    let claimed_offered =
        create_handoff(&mut conn, "handoff-claimed", "session-1", "{}", "{}", now)?;
    claim_handoff(
        &mut conn,
        &claimed_offered.id,
        claimed_offered.generation,
        "device:phone-1",
        "claim-2",
        now,
    )?;
    conn.execute(
        "DELETE FROM events WHERE rowid = ?1",
        [claimed_offered.event_cursor],
    )?;

    let error = acknowledge_handoff(&mut conn, &claimed_offered.id, "device:phone-1", now)
        .expect_err("acknowledgement must reject a removed handoff cursor");
    assert_eq!(error.to_string(), "transcript_diverged");
    assert_eq!(
        get_handoff(&conn, &claimed_offered.id)?.unwrap().state,
        "claimed"
    );
    Ok(())
}

#[test]
fn list_events_with_after_seq_returns_tail() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;

    for i in 1..=4 {
        insert_json_event(
            &conn,
            "session-1",
            "output",
            &serde_json::json!({ "data": format!("line {i}") }),
            "2026-04-27T06:01:00Z",
        )?;
    }

    let all = list_events(&conn, "session-1")?;
    let after_seq = all[1].seq;
    let tail = list_events_with_options(
        &conn,
        "session-1",
        &EventsQueryOptions {
            after_seq: Some(after_seq),
            ..Default::default()
        },
    )?;

    assert_eq!(tail.len(), 2);
    assert!(tail[0].seq > after_seq);
    Ok(())
}

#[test]
fn cast_summary_check_uses_the_partial_index_and_stays_session_scoped() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    for id in ["one", "two"] {
        insert_session(&conn, &session_record(id, "2026-04-27T06:00:00Z"))?;
    }
    for (id, kind) in [
        ("one", "output"),
        ("two", "cast.summary"),
        ("two", "cast.summary"),
    ] {
        insert_json_event(
            &conn,
            id,
            kind,
            &serde_json::json!({}),
            "2026-04-27T06:01:00Z",
        )?;
    }
    assert!(!event_kind_exists(&conn, "one", "cast.summary")?);
    assert!(event_kind_exists(&conn, "two", "cast.summary")?);
    assert!(event_kind_exists(&conn, "one", "output")?);
    let plan = explain_query_plan(
        &conn,
        "SELECT 1 FROM events WHERE session_id = ?1 AND kind = ?2 LIMIT 1",
        params!["one", "cast.summary"],
    )?;
    assert!(
        plan.iter()
            .any(|step| step.contains("idx_events_cast_summary")),
        "{plan:?}"
    );
    Ok(())
}

#[test]
fn event_kind_exists_detects_kind_without_loading_event_payloads() -> Result<()> {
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
    insert_json_event(
        &conn,
        "session-1",
        "cast.summary",
        &serde_json::json!({ "status": "completed", "exitCode": 0 }),
        "2026-04-27T06:02:00Z",
    )?;

    assert!(!event_kind_exists(&conn, "session-1", "input")?);
    assert!(event_kind_exists(&conn, "session-1", "cast.summary")?);
    Ok(())
}

#[test]
fn list_events_with_after_event_id_returns_tail() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;

    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-a".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"a"}"#.to_string(),
            created_at: "2026-04-27T06:01:00Z".to_string(),
        },
    )?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-b".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"b"}"#.to_string(),
            created_at: "2026-04-27T06:02:00Z".to_string(),
        },
    )?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-c".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"c"}"#.to_string(),
            created_at: "2026-04-27T06:03:00Z".to_string(),
        },
    )?;

    let tail = list_events_with_options(
        &conn,
        "session-1",
        &EventsQueryOptions {
            after_event_id: Some("event-a".to_string()),
            ..Default::default()
        },
    )?;

    assert_eq!(tail.len(), 2);
    assert_eq!(tail[0].id, "event-b");
    assert_eq!(tail[1].id, "event-c");
    Ok(())
}

#[test]
fn list_events_with_limit_returns_at_most_n_events() -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let conn = open_store(&temp_dir.path().join("coven.db"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;

    for i in 1..=5 {
        insert_json_event(
            &conn,
            "session-1",
            "output",
            &serde_json::json!({ "data": format!("line {i}") }),
            "2026-04-27T06:01:00Z",
        )?;
    }

    let limited = list_events_with_options(
        &conn,
        "session-1",
        &EventsQueryOptions {
            limit: Some(3),
            ..Default::default()
        },
    )?;

    assert_eq!(limited.len(), 3);
    Ok(())
}

pub(super) fn session_record(id: &str, created_at: &str) -> SessionRecord {
    SessionRecord {
        id: id.to_string(),
        project_root: "/tmp/coven-project".to_string(),
        harness: "codex".to_string(),
        title: format!("Session {id}"),
        status: "active".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: created_at.to_string(),
        updated_at: created_at.to_string(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    }
}

#[test]
fn event_insert_rolls_back_when_attribution_insert_fails() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:01:00Z"))?;
    conn.execute_batch(
        "CREATE TRIGGER reject_event_attribution
             BEFORE INSERT ON event_attributions
             BEGIN
                 SELECT RAISE(ABORT, 'test attribution failure');
             END;",
    )?;
    let event = EventRecord {
        seq: 0,
        id: "event-1".to_string(),
        session_id: "session-1".to_string(),
        kind: "output".to_string(),
        payload_json: r#"{"data":"reply"}"#.to_string(),
        created_at: "2026-04-27T06:01:01Z".to_string(),
    };

    assert!(insert_event(&conn, &event).is_err());
    let event_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM events WHERE id = 'event-1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(event_count, 0);

    Ok(())
}

#[test]
fn latest_active_returns_newest_non_archived_for_project_and_harness() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    conn.execute_batch(
            "INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
               VALUES ('older', '/p', 'codex', 't', 'created', '2026-01-01', '2026-01-01'),
                      ('newer', '/p', 'claude', 't', 'created', '2026-01-02', '2026-01-02'),
                      ('archived', '/p', 'claude', 't', 'created', '2026-01-03', '2026-01-03'),
                      ('other_proj', '/other', 'claude', 't', 'created', '2026-01-04', '2026-01-04');
             UPDATE sessions SET archived_at='2026-01-03' WHERE id='archived';",
        )?;
    let hit = latest_active_for_project(&conn, "/p", "codex")?;
    assert_eq!(hit.as_deref(), Some("older"));
    Ok(())
}

#[test]
fn native_conversation_id_round_trips_for_resume_lookup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("ledger-1", "2026-01-01T00:00:00Z"))?;

    update_session_conversation_id(
        &conn,
        "ledger-1",
        "codex-thread-123",
        "2026-01-02T00:00:00Z",
    )?;

    let ledger = get_session(&conn, "ledger-1")?.expect("ledger row should exist");
    assert_eq!(ledger.conversation_id.as_deref(), Some("codex-thread-123"));
    let resumed = get_latest_session_by_conversation_id(&conn, "codex-thread-123")?
        .expect("native thread id should resolve back to the ledger row");
    assert_eq!(resumed.id, "ledger-1");
    Ok(())
}

#[test]
fn search_events_finds_match_in_payload() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    conn.execute(
        "INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
             VALUES('s1', '/tmp', 'codex', 't', 'created', '2026-01-01', '2026-01-01')",
        [],
    )?;
    conn.execute(
        "INSERT INTO events(id, session_id, kind, payload_json, created_at)
             VALUES('e1', 's1', 'stdout', '{\"text\":\"phoenix rises\"}', '2026-01-01')",
        [],
    )?;
    let hits = search_events(&conn, "phoenix")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, "e1");
    assert_eq!(hits[0].session_id, "s1");
    Ok(())
}

#[test]
fn search_events_treats_numeric_colon_query_as_literal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    conn.execute(
        "INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
             VALUES('s1', '/tmp', 'codex', 't', 'created', '2026-01-01', '2026-01-01')",
        [],
    )?;
    conn.execute(
        "INSERT INTO events(id, session_id, kind, payload_json, created_at)
             VALUES('e1', 's1', 'stdout', '{\"text\":\"demo step 0:\"}', '2026-01-01')",
        [],
    )?;
    let hits = search_events(&conn, "0:")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, "e1");
    Ok(())
}

#[test]
fn open_store_backfills_events_predating_the_fts_index() -> Result<()> {
    // Reproduce a real pre-FTS store: `sessions`/`events` populated before
    // the FTS index and its triggers existed (so the rows were never
    // trigger-indexed). The first `open_store` after upgrade must index
    // them via the backfill — and the *conditional* backfill must behave
    // exactly like the original unconditional one.
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let legacy = Connection::open(&path)?;
    legacy.execute_batch(
        "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY NOT NULL, project_root TEXT NOT NULL,
                 harness TEXT NOT NULL, title TEXT NOT NULL, status TEXT NOT NULL,
                 created_at TEXT NOT NULL, updated_at TEXT NOT NULL
             );
             CREATE TABLE events (
                 id TEXT PRIMARY KEY NOT NULL, session_id TEXT NOT NULL,
                 kind TEXT NOT NULL, payload_json TEXT NOT NULL, created_at TEXT NOT NULL
             );
             INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
                 VALUES('s1', '/tmp', 'codex', 't', 'created', '2026-01-01', '2026-01-01');
             INSERT INTO events(id, session_id, kind, payload_json, created_at)
                 VALUES('e1', 's1', 'stdout', '{\"text\":\"phoenix rises\"}', '2026-01-01');",
    )?;
    drop(legacy);

    // Upgrade open: creates events_fts + triggers, then backfills the
    // pre-existing event (no trigger ever fired for it).
    let upgraded = open_store(&path)?;
    let hits = search_events(&upgraded, "phoenix")?;
    assert_eq!(
        hits.len(),
        1,
        "pre-FTS event should be backfilled into the index"
    );
    assert_eq!(hits[0].event_id, "e1");

    // Re-opening an already-indexed store stays a no-op and keeps working.
    drop(upgraded);
    let reopened = open_store(&path)?;
    assert_eq!(search_events(&reopened, "phoenix")?.len(), 1);
    Ok(())
}

#[test]
fn events_fts_backfill_busy_is_non_fatal() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    insert_session(&conn, &session_record("session-1", "2026-04-27T06:00:00Z"))?;
    insert_event(
        &conn,
        &EventRecord {
            seq: 0,
            id: "event-1".to_string(),
            session_id: "session-1".to_string(),
            kind: "output".to_string(),
            payload_json: r#"{"data":"phoenix rises"}"#.to_string(),
            created_at: "2026-04-27T06:01:00Z".to_string(),
        },
    )?;
    conn.execute(
        "INSERT INTO events_fts(events_fts) VALUES('delete-all')",
        [],
    )?;
    conn.execute(
        "DELETE FROM store_meta WHERE key = 'events_fts_backfill_complete'",
        [],
    )?;
    conn.execute_batch("PRAGMA busy_timeout = 1")?;

    let locker = Connection::open(&path)?;
    locker.execute_batch("PRAGMA busy_timeout = 1; BEGIN IMMEDIATE")?;

    schema::backfill_events_fts_if_needed(&conn)?;

    let complete: Option<String> = conn
        .query_row(
            "SELECT value FROM store_meta WHERE key = 'events_fts_backfill_complete'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    assert_eq!(complete, None);
    Ok(())
}

#[test]
fn vacuum_rebuilds_stale_event_fts_index() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    conn.execute(
        "INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
             VALUES('s1', '/tmp', 'codex', 't', 'created', '2026-01-01', '2026-01-01')",
        [],
    )?;
    conn.execute(
        "INSERT INTO events(id, session_id, kind, payload_json, created_at)
             VALUES('e1', 's1', 'stdout', '{\"text\":\"phoenix rises\"}', '2026-01-01')",
        [],
    )?;
    conn.execute(
        "INSERT INTO events_fts(events_fts) VALUES('delete-all')",
        [],
    )?;
    assert!(search_events(&conn, "phoenix")?.is_empty());
    drop(conn);

    let report = vacuum_store_path(&path)?;

    assert!(report.event_index_rebuilt);
    let conn = open_store(&path)?;
    let hits = search_events(&conn, "phoenix")?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, "e1");
    Ok(())
}

#[test]
fn vacuum_appends_compaction_ledger_for_warded_surface() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    let pre_commitment = vec![0x42; 32];
    conn.execute(
        "INSERT INTO ward_manifest (familiar_id, surface, manifest_id, entry_hash)
             VALUES ('sage', 'SOUL.md', '11111111-1111-1111-1111-111111111111', ?1)",
        [&pre_commitment],
    )?;
    drop(conn);

    vacuum_store_path(&path)?;

    let conn = open_store(&path)?;
    let row = conn.query_row(
        "SELECT familiar_id, ward_hash, diff_hash, files_touched, channel, decision
             FROM ward_audit WHERE event_type = 'compaction_ledger'",
        [],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, Option<Vec<u8>>>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, String>(5)?,
            ))
        },
    )?;
    assert_eq!(row.0, "sage");
    assert_eq!(row.1, pre_commitment);
    assert_eq!(row.2, Some(vec![0x42; 32]));
    assert_eq!(
        serde_json::from_str::<Vec<String>>(&row.3)?,
        vec!["SOUL.md".to_string()]
    );
    assert_eq!(row.4.as_deref(), Some("forced"));
    assert_eq!(row.5, "compacted:unchanged");
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'compaction_ledger'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 1);
    Ok(())
}

#[test]
fn vacuum_without_warded_surfaces_appends_no_compaction_ledger() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    drop(open_store(&path)?);

    vacuum_store_path(&path)?;

    let conn = open_store(&path)?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'compaction_ledger'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(count, 0);
    Ok(())
}

#[test]
fn vacuum_reserves_compaction_audit_before_rebuilding_store_state() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    conn.execute(
        "INSERT INTO sessions (
                id, project_root, harness, title, status, created_at, updated_at
             ) VALUES (
                'session-1', '/repo', 'codex', 'test', 'completed', ?1, ?1
             )",
        ["2026-09-02T18:32:26.179Z"],
    )?;
    conn.execute(
        "INSERT INTO events (
                id, session_id, kind, payload_json, created_at
             ) VALUES (
                'event-1', 'session-1', 'output', '{\"text\":\"evidence\"}', ?1
             )",
        ["2026-09-02T18:32:26.179Z"],
    )?;
    conn.execute(
        "INSERT INTO ward_manifest (familiar_id, surface, manifest_id, entry_hash)
             VALUES ('sage', 'SOUL.md', '11111111-1111-1111-1111-111111111111', ?1)",
        [&vec![0x24; 32]],
    )?;
    conn.execute(
        "INSERT INTO events_fts(events_fts) VALUES('delete-all')",
        [],
    )?;
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'evidence'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    conn.execute(
        "UPDATE coven_ward_audit_capacity
             SET limit_bytes = 1, used_bytes = 1
             WHERE singleton = 1",
        [],
    )?;
    drop(conn);

    let error = vacuum_store_path(&path).expect_err("full audit capacity must block vacuum");

    assert!(
        ward_audit_capacity_failure(&error).is_some(),
        "unexpected error: {error:#}"
    );
    let conn = open_store(&path)?;
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM events_fts WHERE events_fts MATCH 'evidence'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0,
        "vacuum must not rebuild store state before reserving compaction evidence"
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE event_type = 'compaction_ledger'",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    Ok(())
}

fn seed_failing_vacuum(path: &Path) -> Result<()> {
    let conn = open_store(path)?;
    conn.execute(
        "INSERT INTO ward_manifest (familiar_id, surface, manifest_id, entry_hash)
             VALUES ('sage', 'SOUL.md', '11111111-1111-1111-1111-111111111111', ?1)",
        [&vec![0x24; 32]],
    )?;
    conn.execute_batch("DROP TABLE events_fts_docsize")?;
    Ok(())
}

fn ward_audit_reservation_count(path: &Path) -> Result<i64> {
    let conn = open_initialized_store(path)?;
    conn.query_row(
        "SELECT COUNT(*) FROM coven_ward_audit_reservations",
        [],
        |row| row.get(0),
    )
    .map_err(Into::into)
}

#[test]
fn repeated_failed_vacuums_release_reservations_across_restarts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    seed_failing_vacuum(&path)?;

    for _ in 0..3 {
        let error = vacuum_store_path(&path).expect_err("broken FTS rebuild must fail the vacuum");
        assert!(
            format!("{error:#}").contains("failed to rebuild events_fts"),
            "unexpected vacuum failure: {error:#}"
        );
        assert_eq!(
            ward_audit_reservation_count(&path)?,
            0,
            "a restart must not observe capacity retained for work that never vacuumed"
        );
    }
    Ok(())
}

#[test]
fn concurrent_failed_vacuums_release_every_reservation() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    seed_failing_vacuum(&path)?;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let workers = (0..2)
        .map(|_| {
            let path = path.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                vacuum_store_path(&path)
            })
        })
        .collect::<Vec<_>>();

    for worker in workers {
        let error = worker
            .join()
            .expect("vacuum worker did not panic")
            .expect_err("broken FTS rebuild must fail the vacuum");
        assert!(
            format!("{error:#}").contains("failed to rebuild events_fts"),
            "unexpected vacuum failure: {error:#}"
        );
    }
    assert_eq!(ward_audit_reservation_count(&path)?, 0);
    Ok(())
}

#[test]
fn compaction_ledger_keeps_ward_audit_append_only() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    conn.execute(
        "INSERT INTO ward_manifest (familiar_id, surface, manifest_id, entry_hash)
             VALUES ('sage', 'SOUL.md', '11111111-1111-1111-1111-111111111111', ?1)",
        [&vec![0x24; 32]],
    )?;
    drop(conn);

    vacuum_store_path(&path)?;

    let conn = open_store(&path)?;
    let update = conn.execute(
        "UPDATE ward_audit SET decision = 'tampered' WHERE event_type = 'compaction_ledger'",
        [],
    );
    assert!(update.is_err(), "UPDATE must abort on ward_audit");
    let delete = conn.execute(
        "DELETE FROM ward_audit WHERE event_type = 'compaction_ledger'",
        [],
    );
    assert!(delete.is_err(), "DELETE must abort on ward_audit");
    Ok(())
}

#[test]
fn new_columns_default_correctly() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    conn.execute(
        "INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
             VALUES('s1', '/tmp', 'codex', 't', 'created', '2026-01-01', '2026-01-01')",
        [],
    )?;
    let labels: Option<String> =
        conn.query_row("SELECT labels FROM sessions WHERE id='s1'", [], |row| {
            row.get(0)
        })?;
    let visibility: String =
        conn.query_row("SELECT visibility FROM sessions WHERE id='s1'", [], |row| {
            row.get(0)
        })?;
    let familiar_id: Option<String> = conn.query_row(
        "SELECT familiar_id FROM sessions WHERE id='s1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(labels, None);
    assert_eq!(visibility, "private");
    assert_eq!(familiar_id, None);
    Ok(())
}

#[test]
fn familiar_id_round_trips_through_insert_and_list() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let mut nova = session_record("with-fam", "2026-06-03T00:00:00Z");
    nova.familiar_id = Some("nova".to_string());
    let plain = session_record("no-fam", "2026-06-03T00:00:01Z");
    insert_session(&conn, &nova)?;
    insert_session(&conn, &plain)?;

    let listed = list_sessions(&conn)?;
    let with_fam = listed.iter().find(|s| s.id == "with-fam").unwrap();
    let no_fam = listed.iter().find(|s| s.id == "no-fam").unwrap();
    assert_eq!(with_fam.familiar_id.as_deref(), Some("nova"));
    assert_eq!(no_fam.familiar_id, None);
    Ok(())
}

#[test]
fn familiar_id_index_exists_after_open() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    // Sanity: column + index were created by open_store / ensure_familiar_id_column.
    let cols = table_columns(&conn, "sessions")?;
    assert!(
        cols.iter().any(|c| c == "familiar_id"),
        "sessions.familiar_id column missing; cols={cols:?}"
    );
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='index'")?;
    let indexes: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(
        indexes.iter().any(|i| i == "idx_sessions_familiar_id"),
        "idx_sessions_familiar_id missing; indexes={indexes:?}"
    );
    Ok(())
}

#[test]
fn legacy_db_without_familiar_id_column_migrates_in_place() -> Result<()> {
    // Simulate a pre-feature store: a session row that pre-dates the
    // familiar_id column. open_store must add the column without
    // dropping or rewriting any existing rows.
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("legacy.sqlite3");
    {
        let legacy = Connection::open(&path)?;
        legacy.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY NOT NULL,
                    project_root TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    title TEXT NOT NULL,
                    status TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                INSERT INTO sessions(id, project_root, harness, title, status, created_at, updated_at)
                  VALUES ('legacy-1', '/tmp', 'codex', 'old', 'completed', '2026-01-01', '2026-01-01');",
            )?;
    }
    let conn = open_store(&path)?;
    let cols = table_columns(&conn, "sessions")?;
    assert!(cols.iter().any(|c| c == "familiar_id"));
    let familiar_id: Option<String> = conn.query_row(
        "SELECT familiar_id FROM sessions WHERE id='legacy-1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(familiar_id, None);
    Ok(())
}

pub(super) fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)?;
    Ok(columns)
}

pub(super) fn fake_openai_key() -> String {
    format!("sk-{}", "a".repeat(40))
}

pub(super) fn fake_github_token() -> String {
    format!("ghp_{}", "b".repeat(40))
}

#[test]
fn external_session_fields_round_trip_via_get_and_list() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;

    // Insert an external session with a transcript path.
    let external = SessionRecord {
        id: "ext-sess-1".to_string(),
        project_root: "/tmp/proj".to_string(),
        harness: "engine".to_string(),
        title: "Engine run".to_string(),
        status: "running".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-07-12T10:00:00Z".to_string(),
        updated_at: "2026-07-12T10:00:00Z".to_string(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: true,
        transcript_path: Some("/tmp/proj/.claude/transcripts/ext-sess-1.jsonl".to_string()),
    };
    insert_session(&conn, &external)?;

    // Insert a regular (non-external) session without a transcript path.
    let internal = SessionRecord {
        id: "int-sess-1".to_string(),
        project_root: "/tmp/proj".to_string(),
        harness: "codex".to_string(),
        title: "Normal run".to_string(),
        status: "created".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-07-12T10:01:00Z".to_string(),
        updated_at: "2026-07-12T10:01:00Z".to_string(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    insert_session(&conn, &internal)?;

    // Round-trip via get_session.
    let got_ext = get_session(&conn, "ext-sess-1")?.expect("external session should exist");
    assert!(got_ext.external, "external flag should be true");
    assert_eq!(
        got_ext.transcript_path.as_deref(),
        Some("/tmp/proj/.claude/transcripts/ext-sess-1.jsonl")
    );

    let got_int = get_session(&conn, "int-sess-1")?.expect("internal session should exist");
    assert!(
        !got_int.external,
        "internal session external flag should be false"
    );
    assert!(
        got_int.transcript_path.is_none(),
        "internal session should have no transcript"
    );

    // Round-trip via list_sessions.
    let all = list_sessions(&conn)?;
    let ext_in_list = all
        .iter()
        .find(|s| s.id == "ext-sess-1")
        .expect("ext in list");
    let int_in_list = all
        .iter()
        .find(|s| s.id == "int-sess-1")
        .expect("int in list");
    assert!(ext_in_list.external);
    assert!(!int_in_list.external);
    assert!(ext_in_list.transcript_path.is_some());
    assert!(int_in_list.transcript_path.is_none());

    Ok(())
}
