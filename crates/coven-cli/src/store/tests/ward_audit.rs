use super::*;

const TEST_WARD_AUDIT_CAPACITY_BYTES: i64 = 256 * 1024 * 1024;
const TEST_WARD_AUDIT_WAL_LIMIT_BYTES: i64 = 128 * 1024 * 1024;
const TEST_WARD_AUDIT_JOURNAL_RETAIN_BYTES: i64 = 16 * 1024 * 1024;

#[test]
fn restore_publication_schema_is_idempotent_and_rejects_foreign_key_or_shape_drift() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("publication.sqlite3");
    let conn = open_store(&path)?;
    let table: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='coven_restore_publications'",
        [],
        |row| row.get(0),
    )?;
    assert!(table.contains("restore_receipt_id INTEGER REFERENCES ward_audit(id)"));
    assert!(table.contains("submission_id INTEGER NOT NULL REFERENCES ward_audit(id)"));
    assert!(table.contains("stage_name TEXT NOT NULL UNIQUE"));
    let bad_reference = conn.execute(
        "INSERT INTO coven_restore_publications
         (proposal_id,submission_id,restore_receipt_id,stage_name,pending_name,replay_sha256,state)
         VALUES ('00000000-0000-0000-0000-000000000002',999999,NULL,'.stage','pending.json',?1,'prepared')",
        ["00".repeat(32)],
    );
    assert!(
        bad_reference.is_err(),
        "publication must reference a real submission"
    );
    drop(conn);
    let conn = open_store(&path)?;
    let reopened: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table' AND name='coven_restore_publications'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(reopened, table);
    let capacity_schema: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table'
         AND name='coven_restore_publication_capacity'",
        [],
        |row| row.get(0),
    )?;
    let capacity: (i64, i64) = conn.query_row(
        "SELECT per_window_limit,store_limit FROM coven_restore_publication_capacity
         WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(capacity, (64, 4096));
    assert!(conn
        .execute(
            "UPDATE coven_restore_publication_capacity SET per_window_limit=0 WHERE singleton=1",
            [],
        )
        .is_err());
    assert_eq!(
        conn.execute(
            "UPDATE coven_restore_publication_capacity SET per_window_limit=128 WHERE singleton=1",
            [],
        )?,
        1
    );
    drop(conn);
    let conn = open_store(&path)?;
    assert_eq!(
        conn.query_row(
            "SELECT per_window_limit FROM coven_restore_publication_capacity WHERE singleton=1",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        128
    );
    assert_eq!(
        conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table'
         AND name='coven_restore_publication_capacity'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        capacity_schema
    );
    let stage_schema: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='table'
         AND name='coven_restore_stage_capacity'",
        [],
        |row| row.get(0),
    )?;
    let stage_limits: (i64, i64) = conn.query_row(
        "SELECT count_limit,bytes_limit FROM coven_restore_stage_capacity WHERE singleton=1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(stage_limits, (64, 67_108_864));
    assert!(conn
        .execute(
            "UPDATE coven_restore_stage_capacity SET count_limit=0 WHERE singleton=1",
            [],
        )
        .is_err());
    assert!(conn
        .execute(
            "UPDATE coven_restore_stage_capacity SET bytes_limit=0 WHERE singleton=1",
            [],
        )
        .is_err());
    assert_eq!(
        conn.execute(
            "UPDATE coven_restore_stage_capacity SET count_limit=65,bytes_limit=67108865
             WHERE singleton=1",
            [],
        )?,
        1
    );
    drop(conn);
    let conn = open_store(&path)?;
    assert_eq!(
        conn.query_row(
            "SELECT count_limit,bytes_limit FROM coven_restore_stage_capacity WHERE singleton=1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?,
        (65, 67_108_865)
    );
    assert_eq!(
        conn.query_row(
            "SELECT sql FROM sqlite_schema WHERE type='table'
             AND name='coven_restore_stage_capacity'",
            [],
            |row| row.get::<_, String>(0),
        )?,
        stage_schema
    );
    drop(conn);

    let malformed = temp.path().join("malformed-publication.sqlite3");
    Connection::open(&malformed)?.execute_batch(
        "CREATE TABLE coven_restore_publications(publication_id TEXT PRIMARY KEY, stage_name TEXT)",
    )?;
    let Err(error) = open_store(&malformed) else {
        panic!("malformed publication schema must fail closed");
    };
    assert!(format!("{error:#}").contains("restore publication schema"));
    let malformed_capacity = temp.path().join("malformed-publication-capacity.sqlite3");
    Connection::open(&malformed_capacity)?.execute_batch(
        "CREATE TABLE coven_restore_publication_capacity(singleton TEXT PRIMARY KEY)",
    )?;
    let Err(error) = open_store(&malformed_capacity) else {
        panic!("malformed publication capacity schema must fail closed");
    };
    assert!(format!("{error:#}").contains("restore publication schema"));
    let malformed_stage_capacity = temp.path().join("malformed-stage-capacity.sqlite3");
    Connection::open(&malformed_stage_capacity)?
        .execute_batch("CREATE TABLE coven_restore_stage_capacity(singleton TEXT PRIMARY KEY)")?;
    let Err(error) = open_store(&malformed_stage_capacity) else {
        panic!("malformed stage capacity schema must fail closed");
    };
    assert!(format!("{error:#}").contains("restore publication schema"));
    Ok(())
}
const TEST_CAPACITY_TABLE_SQL: &str = "
        CREATE TABLE IF NOT EXISTS coven_ward_audit_capacity (
            singleton          INTEGER PRIMARY KEY CHECK (singleton = 1),
            limit_bytes        INTEGER NOT NULL CHECK (limit_bytes > 0),
            used_bytes         INTEGER NOT NULL CHECK (used_bytes >= 0),
            row_overhead_bytes INTEGER NOT NULL CHECK (row_overhead_bytes > 0),
            wal_limit_bytes    INTEGER NOT NULL CHECK (wal_limit_bytes > 0)
        );
        INSERT OR IGNORE INTO coven_ward_audit_capacity (
            singleton, limit_bytes, used_bytes, row_overhead_bytes, wal_limit_bytes
        ) VALUES (1, 268435456, 0, 16384, 134217728);
    ";

pub(super) fn configure_small_audit_capacity(conn: &Connection, limit_bytes: i64) -> Result<()> {
    conn.execute_batch(TEST_CAPACITY_TABLE_SQL)?;
    conn.execute(
        "UPDATE coven_ward_audit_capacity
             SET limit_bytes = ?1, used_bytes = 0
             WHERE singleton = 1",
        [limit_bytes],
    )?;
    Ok(())
}

fn test_audit_row_charge(conn: &Connection) -> Result<i64> {
    let row_overhead: i64 = conn.query_row(
        "SELECT row_overhead_bytes
             FROM coven_ward_audit_capacity
             WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    let event_type = "validation_verdict";
    let familiar_id = "sage";
    let decision = "permit";
    let files_touched = "[]";
    let timestamp = "2026-09-02T18:32:26.179Z";
    Ok(row_overhead
        + i64::try_from(
            event_type.len()
                + familiar_id.len()
                + 32
                + decision.len()
                + files_touched.len()
                + timestamp.len()
                + timestamp.len()
                + 24
                + event_type.len()
                + familiar_id.len()
                + 24
                + 24,
        )?)
}

fn insert_capacity_test_audit(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "INSERT INTO ward_audit (
                event_type, familiar_id, ward_hash, decision, files_touched,
                submitted_at, decided_at
             ) VALUES (
                'validation_verdict', 'sage', ?1, 'permit', '[]', ?2, ?2
             )",
        rusqlite::params![vec![0x42_u8; 32], "2026-09-02T18:32:26.179Z",],
    )
}

#[test]
fn ward_audit_capacity_policy_initializes_durable_counter_and_connection_trigger() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;

    let table_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM main.sqlite_master
             WHERE type = 'table' AND name = 'coven_ward_audit_capacity'",
        [],
        |row| row.get(0),
    )?;
    let trigger_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM temp.sqlite_master
             WHERE type = 'trigger' AND name = 'coven_ward_audit_capacity_insert'",
        [],
        |row| row.get(0),
    )?;

    assert_eq!(table_count, 1);
    assert_eq!(trigger_count, 1);
    let (limit, used, overhead): (i64, i64, i64) = conn.query_row(
        "SELECT limit_bytes, used_bytes, row_overhead_bytes
             FROM coven_ward_audit_capacity
             WHERE singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    assert_eq!(limit, TEST_WARD_AUDIT_CAPACITY_BYTES);
    assert_eq!(used, 0);
    assert_eq!(overhead, page_size * 4);
    Ok(())
}

#[test]
fn ward_audit_capacity_policy_persists_the_wal_admission_limit() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;

    let column_count: i64 = conn.query_row(
        "SELECT COUNT(*)
             FROM pragma_table_info('coven_ward_audit_capacity')
             WHERE name = 'wal_limit_bytes'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(column_count, 1);
    let wal_limit: i64 = conn.query_row(
        "SELECT wal_limit_bytes
             FROM coven_ward_audit_capacity
             WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(wal_limit, TEST_WARD_AUDIT_WAL_LIMIT_BYTES);
    Ok(())
}

#[test]
fn ward_audit_capacity_fills_exactly_and_preserves_existing_evidence() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let charge = test_audit_row_charge(&conn)?;
    configure_small_audit_capacity(&conn, charge)?;

    insert_capacity_test_audit(&conn)?;
    let second = insert_capacity_test_audit(&conn);

    assert!(second.is_err(), "the first byte beyond capacity must fail");
    let (used, count, decision): (i64, i64, String) = conn.query_row(
        "SELECT capacity.used_bytes, COUNT(audit.id), MIN(audit.decision)
             FROM coven_ward_audit_capacity AS capacity
             LEFT JOIN ward_audit AS audit ON TRUE
             WHERE capacity.singleton = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    assert_eq!(used, charge);
    assert_eq!(count, 1);
    assert_eq!(decision, "permit");
    Ok(())
}

#[test]
fn ward_audit_capacity_serializes_concurrent_writers() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let setup = open_store(&path)?;
    configure_small_audit_capacity(&setup, i64::MAX)?;
    let charge = test_audit_row_charge(&setup)?;
    configure_small_audit_capacity(&setup, charge)?;
    drop(setup);

    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let writers = (0..8)
        .map(|_| {
            let path = path.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || -> Result<bool> {
                let conn = open_initialized_store(&path)?;
                barrier.wait();
                Ok(insert_capacity_test_audit(&conn).is_ok())
            })
        })
        .collect::<Vec<_>>();
    let admitted = writers
        .into_iter()
        .map(|writer| writer.join().expect("capacity writer did not panic"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(|admitted| *admitted)
        .count();

    assert_eq!(admitted, 1);
    let conn = open_initialized_store(&path)?;
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
    assert_eq!(count, 1);
    Ok(())
}

#[test]
fn ward_audit_capacity_survives_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let charge = test_audit_row_charge(&conn)?;
    configure_small_audit_capacity(&conn, charge)?;
    insert_capacity_test_audit(&conn)?;
    drop(conn);

    initialize_store(&path)?;
    let reopened = open_initialized_store(&path)?;
    let second = insert_capacity_test_audit(&reopened);

    assert!(second.is_err());
    let used: i64 = reopened.query_row(
        "SELECT used_bytes FROM coven_ward_audit_capacity WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(used, charge);
    let decision: String = reopened.query_row(
        "SELECT decision FROM ward_audit ORDER BY id LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(decision, "permit");
    Ok(())
}

#[test]
fn ward_audit_reservation_survives_restart_and_protects_reserved_bytes() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let charge = test_audit_row_charge(&conn)?;
    configure_small_audit_capacity(&conn, charge)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS coven_ward_audit_reservations (
                token          TEXT PRIMARY KEY NOT NULL,
                purpose        TEXT NOT NULL,
                reserved_bytes INTEGER NOT NULL CHECK (reserved_bytes >= 0),
                created_at     TEXT NOT NULL
             );",
    )?;
    conn.execute(
        "INSERT INTO coven_ward_audit_reservations (
                token, purpose, reserved_bytes, created_at
             ) VALUES ('test-reservation', 'restart-test', ?1, '2026-09-02T18:32:26.179Z')",
        [charge],
    )?;
    drop(conn);

    initialize_store(&path)?;
    let reopened = open_initialized_store(&path)?;
    let unreserved = insert_capacity_test_audit(&reopened);

    assert!(
        unreserved.is_err(),
        "an unreserved writer must not consume durable reserved capacity"
    );
    let reservation: (String, i64) = reopened.query_row(
        "SELECT purpose, reserved_bytes
             FROM coven_ward_audit_reservations
             WHERE token = ?1",
        ["test-reservation"],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(reservation, ("restart-test".to_string(), charge));
    assert_eq!(
        reopened.query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

fn grow_ward_audit_test_wal_past(
    conn: &Connection,
    store_path: &Path,
    minimum_bytes: u64,
) -> Result<u64> {
    conn.execute_batch(
        "PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE IF NOT EXISTS ward_audit_wal_fill (
                 id INTEGER PRIMARY KEY,
                 payload BLOB NOT NULL
             );",
    )?;
    let wal_path = wal_path(store_path);
    for _ in 0..64 {
        conn.execute(
            "INSERT INTO ward_audit_wal_fill(payload) VALUES(zeroblob(65536))",
            [],
        )?;
        let wal_bytes = std::fs::metadata(&wal_path)
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        if wal_bytes > minimum_bytes {
            return Ok(wal_bytes);
        }
    }
    anyhow::bail!("test WAL did not grow beyond {minimum_bytes} bytes")
}

#[test]
fn reused_ward_audit_reservation_rechecks_pinned_wal_after_restart() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let writer = open_store(&path)?;
    configure_small_audit_capacity(&writer, i64::MAX)?;
    let required = ward_audit_reservation_bytes(&writer, 1, 0)?;
    WardAuditReservation::acquire(
        &writer,
        &path,
        "restart-wal-reservation",
        "restart-wal-test",
        required,
    )?
    .preserve()?;

    let wal_limit = required
        .checked_add(64 * 1024)
        .context("test WAL limit overflowed")?;
    writer.execute(
        "UPDATE coven_ward_audit_capacity
             SET wal_limit_bytes = ?1
             WHERE singleton = 1",
        [i64::try_from(wal_limit)?],
    )?;
    let pinned_reader = Connection::open(&path)?;
    pinned_reader.execute_batch("BEGIN; SELECT COUNT(*) FROM ward_audit;")?;
    grow_ward_audit_test_wal_past(&writer, &path, wal_limit)?;
    drop(writer);

    let reopened = open_initialized_store(&path)?;
    let error = match WardAuditReservation::acquire(
        &reopened,
        &path,
        "restart-wal-reservation",
        "restart-wal-test",
        required,
    ) {
        Ok(reservation) => {
            reservation.preserve()?;
            anyhow::bail!("reused reservation bypassed pinned WAL admission")
        }
        Err(error) => error,
    };

    assert!(matches!(
        ward_audit_capacity_failure(&error),
        Some(WardAuditCapacityExceeded {
            resource: WardAuditCapacityResource::Wal,
            ..
        })
    ));
    assert_eq!(
        reopened.query_row(
            "SELECT COUNT(*) FROM temp.coven_active_ward_audit_reservation",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    assert_eq!(
        reopened.query_row(
            "SELECT COUNT(*) FROM coven_ward_audit_reservations
                 WHERE token = ?1",
            ["restart-wal-reservation"],
            |row| row.get::<_, i64>(0),
        )?,
        1
    );
    drop(pinned_reader);
    Ok(())
}

#[test]
fn reused_ward_audit_reservation_rechecks_ledger_without_double_counting() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let conn = open_store(&path)?;
    configure_small_audit_capacity(&conn, i64::MAX)?;
    let required = ward_audit_reservation_bytes(&conn, 1, 0)?;
    WardAuditReservation::acquire(
        &conn,
        &path,
        "ledger-reuse-reservation",
        "ledger-reuse-test",
        required,
    )?
    .preserve()?;

    conn.execute(
        "UPDATE coven_ward_audit_capacity
             SET limit_bytes = ?1
             WHERE singleton = 1",
        [i64::try_from(required)?],
    )?;
    WardAuditReservation::acquire(
        &conn,
        &path,
        "ledger-reuse-reservation",
        "ledger-reuse-test",
        required,
    )?
    .preserve()?;

    conn.execute(
        "UPDATE coven_ward_audit_capacity
             SET limit_bytes = ?1
             WHERE singleton = 1",
        [i64::try_from(required.saturating_sub(1))?],
    )?;
    let error = match WardAuditReservation::acquire(
        &conn,
        &path,
        "ledger-reuse-reservation",
        "ledger-reuse-test",
        required,
    ) {
        Ok(reservation) => {
            reservation.preserve()?;
            anyhow::bail!("reused reservation bypassed ledger admission")
        }
        Err(error) => error,
    };

    assert!(matches!(
        ward_audit_capacity_failure(&error),
        Some(WardAuditCapacityExceeded {
            resource: WardAuditCapacityResource::Ledger,
            ..
        })
    ));
    let reserved: i64 = conn.query_row(
        "SELECT reserved_bytes FROM coven_ward_audit_reservations
             WHERE token = ?1",
        ["ledger-reuse-reservation"],
        |row| row.get(0),
    )?;
    assert_eq!(u64::try_from(reserved)?, required);
    Ok(())
}

#[test]
fn ward_audit_wal_policy_matches_capacity_checkpoint_bounds() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;

    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let autocheckpoint_pages: i64 =
        conn.query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))?;
    let journal_size_limit: i64 =
        conn.query_row("PRAGMA journal_size_limit", [], |row| row.get(0))?;

    assert_eq!(autocheckpoint_pages * page_size, 4 * 1024 * 1024);
    assert_eq!(journal_size_limit, TEST_WARD_AUDIT_JOURNAL_RETAIN_BYTES);
    assert!(TEST_WARD_AUDIT_WAL_LIMIT_BYTES > journal_size_limit);
    Ok(())
}

const LEGACY_WARD_AUDIT_V013_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS ward_audit (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type    TEXT    NOT NULL CHECK (event_type IN (
                      'proposal_submitted','proposal_approved','proposal_rejected',
                      'proposal_vetoed','ward_updated','validation_verdict',
                      'compaction_ledger')),
    proposal_id   TEXT,
    familiar_id   TEXT    NOT NULL,
    ward_version  TEXT,
    ward_hash     BLOB    NOT NULL,
    tier          TEXT,
    decision      TEXT    NOT NULL,
    approver      TEXT,
    diff_hash     BLOB,
    files_touched TEXT    NOT NULL, -- JSON array of surface ids
    channel       TEXT,
    thread_id     TEXT,
    submitted_at  TEXT    NOT NULL, -- RFC 3339
    decided_at    TEXT    NOT NULL, -- RFC 3339
    recorded_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX IF NOT EXISTS ward_audit_familiar_idx ON ward_audit (familiar_id, recorded_at);
CREATE INDEX IF NOT EXISTS ward_audit_event_idx    ON ward_audit (event_type, recorded_at);

CREATE TRIGGER IF NOT EXISTS ward_audit_append_only_update
BEFORE UPDATE ON ward_audit
BEGIN
    SELECT RAISE(ABORT, 'ward_audit is append-only (RFC-0001 §5.6)');
END;

CREATE TRIGGER IF NOT EXISTS ward_audit_append_only_delete
BEFORE DELETE ON ward_audit
BEGIN
    SELECT RAISE(ABORT, 'ward_audit is append-only (RFC-0001 §5.6)');
END;
    "#;

const UNKNOWN_WARD_AUDIT_WITH_DETAIL_SQL: &str = r#"
        CREATE TABLE ward_audit (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            event_type    TEXT    NOT NULL,
            proposal_id   TEXT,
            familiar_id   TEXT    NOT NULL,
            ward_version  TEXT,
            ward_hash     BLOB    NOT NULL,
            tier          TEXT,
            decision      TEXT    NOT NULL,
            approver      TEXT,
            diff_hash     BLOB,
            detail        TEXT,
            files_touched TEXT    NOT NULL,
            channel       TEXT,
            thread_id     TEXT,
            submitted_at  TEXT    NOT NULL,
            decided_at    TEXT    NOT NULL,
            recorded_at   TEXT    NOT NULL
        );
    "#;

#[derive(Debug, PartialEq, Eq)]
struct LegacyWardAuditRow {
    id: i64,
    event_type: String,
    proposal_id: Option<String>,
    familiar_id: String,
    ward_version: Option<String>,
    ward_hash: Vec<u8>,
    tier: Option<String>,
    decision: String,
    approver: Option<String>,
    diff_hash: Option<Vec<u8>>,
    detail: Option<String>,
    files_touched: String,
    channel: Option<String>,
    thread_id: Option<String>,
    submitted_at: String,
    decided_at: String,
    recorded_at: String,
}

pub(super) fn assert_ward_audit_schema_state(conn: &Connection, expected: &str) -> Result<()> {
    assert_eq!(schema::load_ward_audit_schema_state(conn)?, expected);
    Ok(())
}

fn insert_legacy_ward_audit_row(conn: &Connection, detail: Option<&str>) -> Result<()> {
    if let Some(detail) = detail {
        conn.execute(
            "INSERT INTO ward_audit (
                    id, event_type, proposal_id, familiar_id, ward_version, ward_hash,
                    tier, decision, approver, diff_hash, detail, files_touched,
                    channel, thread_id, submitted_at, decided_at, recorded_at
                 ) VALUES (
                    7, 'proposal_submitted', NULL, 'sage', 'legacy-v1', ?1,
                    'reviewed', 'pending', NULL, ?2, ?4, ?3,
                    'mutation', 'thread-legacy', '2026-07-01T00:00:00Z',
                    '2026-07-01T00:00:01Z', '2026-07-01T00:00:02Z'
                 )",
            params![
                vec![0x11_u8; 32],
                vec![0x22_u8; 32],
                r#"["SOUL.md"]"#,
                detail
            ],
        )?;
    } else {
        conn.execute(
            "INSERT INTO ward_audit (
                    id, event_type, proposal_id, familiar_id, ward_version, ward_hash,
                    tier, decision, approver, diff_hash, files_touched,
                    channel, thread_id, submitted_at, decided_at, recorded_at
                 ) VALUES (
                    7, 'proposal_submitted', NULL, 'sage', 'legacy-v1', ?1,
                    'reviewed', 'pending', NULL, ?2, ?3,
                    'mutation', 'thread-legacy', '2026-07-01T00:00:00Z',
                    '2026-07-01T00:00:01Z', '2026-07-01T00:00:02Z'
                 )",
            params![vec![0x11_u8; 32], vec![0x22_u8; 32], r#"["SOUL.md"]"#],
        )?;
    }
    Ok(())
}

fn assert_legacy_ward_audit_row(conn: &Connection, expected_detail: Option<&str>) -> Result<()> {
    let row = conn.query_row(
        "SELECT id, event_type, proposal_id, familiar_id, ward_version, ward_hash,
                    tier, decision, approver, diff_hash, detail, files_touched,
                    channel, thread_id, submitted_at, decided_at, recorded_at
             FROM ward_audit WHERE id = 7",
        [],
        |row| {
            Ok(LegacyWardAuditRow {
                id: row.get(0)?,
                event_type: row.get(1)?,
                proposal_id: row.get(2)?,
                familiar_id: row.get(3)?,
                ward_version: row.get(4)?,
                ward_hash: row.get(5)?,
                tier: row.get(6)?,
                decision: row.get(7)?,
                approver: row.get(8)?,
                diff_hash: row.get(9)?,
                detail: row.get(10)?,
                files_touched: row.get(11)?,
                channel: row.get(12)?,
                thread_id: row.get(13)?,
                submitted_at: row.get(14)?,
                decided_at: row.get(15)?,
                recorded_at: row.get(16)?,
            })
        },
    )?;
    assert_eq!(
        row,
        LegacyWardAuditRow {
            id: 7,
            event_type: "proposal_submitted".to_string(),
            proposal_id: None,
            familiar_id: "sage".to_string(),
            ward_version: Some("legacy-v1".to_string()),
            ward_hash: vec![0x11; 32],
            tier: Some("reviewed".to_string()),
            decision: "pending".to_string(),
            approver: None,
            diff_hash: Some(vec![0x22; 32]),
            detail: expected_detail.map(str::to_string),
            files_touched: r#"["SOUL.md"]"#.to_string(),
            channel: Some("mutation".to_string()),
            thread_id: Some("thread-legacy".to_string()),
            submitted_at: "2026-07-01T00:00:00Z".to_string(),
            decided_at: "2026-07-01T00:00:01Z".to_string(),
            recorded_at: "2026-07-01T00:00:02Z".to_string(),
        }
    );
    Ok(())
}

#[test]
fn ward_audit_fresh_store_has_exact_current_fingerprint() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_exact_legacy_schema_migrates_without_losing_history() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)?;
    insert_legacy_ward_audit_row(&conn, None)?;
    drop(conn);

    let conn = open_store(&path)?;

    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_concurrent_legacy_migrators_converge_on_current() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    let setup = Connection::open(&path)?;
    setup.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)?;
    insert_legacy_ward_audit_row(&setup, None)?;
    drop(setup);

    let connections = (0..2)
        .map(|_| {
            let conn = Connection::open(&path)?;
            schema::configure_initializing_connection(&conn)?;
            let state = schema::load_ward_audit_schema_state(&conn)?;
            assert_eq!(
                state,
                coven_threads_core::WARD_AUDIT_SCHEMA_STATE_LEGACY_V013
            );
            Ok((conn, state))
        })
        .collect::<Result<Vec<_>>>()?;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles = connections
        .into_iter()
        .map(|(conn, state)| {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                schema::apply_ward_audit_schema_state(&conn, &state)
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("migrator thread panicked")?;
    }
    let conn = Connection::open(&path)?;
    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

/// An exact v0.2.0 store holding the legacy row (id 7), as a daemon built
/// against coven-threads-core 0.2.0 leaves it.
fn exact_v020_store_with_legacy_row(path: &Path) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)?;
    insert_legacy_ward_audit_row(&conn, None)?;
    conn.execute_batch(coven_threads_core::WARD_AUDIT_MIGRATION_V020_SQL)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
    )?;
    Ok(())
}

/// `coven_window_replay.submission_id` references `ward_audit(id)`, and
/// both Threads migrations rebuild `ward_audit`. A store upgraded while a
/// veto window is open must open, keep the reference, and keep foreign
/// keys on. (Found by the parallel threads-030-adoption session, #1949
/// comment 7477237984.)
fn assert_open_window_survives_migration(path: &Path) -> Result<()> {
    let setup = Connection::open(path)?;
    let submission: i64 =
        setup.query_row("SELECT MAX(id) FROM ward_audit", [], |row| row.get(0))?;
    setup.execute_batch(
        "CREATE TABLE coven_window_replay (
                proposal_id TEXT PRIMARY KEY NOT NULL,
                submission_id INTEGER UNIQUE NOT NULL REFERENCES ward_audit(id),
                envelope BLOB NOT NULL,
                visibility_interrupted INTEGER NOT NULL DEFAULT 0
                    CHECK (visibility_interrupted IN (0,1))
             );",
    )?;
    setup.execute(
        "INSERT INTO coven_window_replay (proposal_id, submission_id, envelope)
             VALUES ('open-window', ?1, x'00')",
        [submission],
    )?;
    drop(setup);

    let conn = open_store(path)?;

    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    assert_legacy_ward_audit_row(&conn, None)?;
    let kept: i64 = conn.query_row(
        "SELECT submission_id FROM coven_window_replay WHERE proposal_id = 'open-window'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(kept, submission);
    let violations: i64 =
        conn.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| {
            row.get(0)
        })?;
    assert_eq!(violations, 0);
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    assert_eq!(
        foreign_keys, 1,
        "foreign keys must stay on after the migration"
    );
    Ok(())
}

#[test]
fn ward_audit_v030_migration_keeps_open_window_replay_references() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;
    assert_open_window_survives_migration(&path)
}

#[test]
fn ward_audit_legacy_migration_keeps_open_window_replay_references() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)?;
        insert_legacy_ward_audit_row(&conn, None)?;
    }
    assert_open_window_survives_migration(&path)
}

/// A `coven_window_replay` row whose submission is not in `ward_audit`.
/// Foreign keys are on for every Coven connection, so only a rebuild that
/// loses a row, or damage, can leave one. Seeded here with them off.
fn seed_dangling_window_replay_reference(path: &Path) -> Result<i64> {
    let setup = Connection::open(path)?;
    let dangling: i64 = setup.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1000 FROM ward_audit",
        [],
        |row| row.get(0),
    )?;
    setup.execute_batch(
        "PRAGMA foreign_keys = OFF;
             CREATE TABLE IF NOT EXISTS coven_window_replay (
                proposal_id TEXT PRIMARY KEY NOT NULL,
                submission_id INTEGER UNIQUE NOT NULL REFERENCES ward_audit(id),
                envelope BLOB NOT NULL,
                visibility_interrupted INTEGER NOT NULL DEFAULT 0
                    CHECK (visibility_interrupted IN (0,1))
             );",
    )?;
    setup.execute(
        "INSERT INTO coven_window_replay (proposal_id, submission_id, envelope)
             VALUES ('dangling-window', ?1, x'00')",
        [dangling],
    )?;
    Ok(dangling)
}

fn assert_dangling_reference_refuses_open(path: &Path, expected_state: &str) -> Result<()> {
    let dangling = seed_dangling_window_replay_reference(path)?;
    // Twice: the refusal must not depend on which process saw the store
    // first.
    for attempt in 1..=2 {
        let error = initialize_store(path)
            .err()
            .with_context(|| format!("open {attempt} accepted a dangling reference"))?;
        assert!(
            format!("{error:#}").contains("dangling"),
            "open {attempt} failed for another reason: {error:#}"
        );
        let conn = Connection::open(path)?;
        assert_ward_audit_schema_state(&conn, expected_state)?;
        // The legacy shape has no `detail` column, so count the seeded
        // row (id 7) instead of reading it through the current columns.
        let ledger: (i64, i64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(id = 7), 0) FROM ward_audit",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(ledger, (1, 1), "the ledger must be left as it was");
        let kept: i64 = conn.query_row(
            "SELECT submission_id FROM coven_window_replay
                 WHERE proposal_id = 'dangling-window'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(
            kept, dangling,
            "the refusal must not repair or drop the row"
        );
    }
    Ok(())
}

/// Review M1 on #1951. The check for references that dangle after a
/// rebuild ran after the migration had committed, and its error was then
/// read as "a concurrent migrator already got there". A store with a
/// dangling reference into `ward_audit` must refuse to open, and must not
/// be migrated first.
#[test]
fn ward_audit_v030_migration_refuses_a_dangling_window_replay_reference() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;
    assert_dangling_reference_refuses_open(
        &path,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
    )
}

#[test]
fn ward_audit_legacy_migration_refuses_a_dangling_window_replay_reference() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    {
        let conn = Connection::open(&path)?;
        conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)?;
        insert_legacy_ward_audit_row(&conn, None)?;
    }
    assert_dangling_reference_refuses_open(
        &path,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_LEGACY_V013,
    )
}

/// The same refusal once the store is already `current_v030`: no rebuild
/// runs, so nothing but an explicit check would notice.
#[test]
fn a_current_v030_store_refuses_a_dangling_window_replay_reference() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;
    initialize_store(&path)?;
    assert_dangling_reference_refuses_open(
        &path,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )
}

/// Delta review of #1949, Minor 2. With no `ward_audit` table at all,
/// every replay row dangles. Creating an empty ledger first would hide
/// that the ledger was lost: the store must be refused as it is.
#[test]
fn a_store_without_a_ledger_refuses_a_dangling_window_replay_reference() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    {
        let setup = Connection::open(&path)?;
        setup.execute_batch(
            "PRAGMA foreign_keys = OFF;
                 CREATE TABLE coven_window_replay (
                    proposal_id TEXT PRIMARY KEY NOT NULL,
                    submission_id INTEGER UNIQUE NOT NULL REFERENCES ward_audit(id),
                    envelope BLOB NOT NULL,
                    visibility_interrupted INTEGER NOT NULL DEFAULT 0
                        CHECK (visibility_interrupted IN (0,1))
                 );
                 INSERT INTO coven_window_replay (proposal_id, submission_id, envelope)
                 VALUES ('dangling-window', 1000, x'00');",
        )?;
    }
    for attempt in 1..=2 {
        let error = initialize_store(&path)
            .err()
            .with_context(|| format!("open {attempt} accepted a dangling reference"))?;
        assert!(
            format!("{error:#}").contains("dangling"),
            "open {attempt} failed for another reason: {error:#}"
        );
        let conn = Connection::open(&path)?;
        assert_ward_audit_schema_state(&conn, coven_threads_core::WARD_AUDIT_SCHEMA_STATE_MISSING)
            .with_context(|| format!("open {attempt} created a ledger before refusing"))?;
        let kept: i64 = conn.query_row(
            "SELECT submission_id FROM coven_window_replay
                 WHERE proposal_id = 'dangling-window'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(kept, 1000, "the refusal must not repair or drop the row");
    }
    Ok(())
}

#[test]
fn ward_audit_exact_v020_store_migrates_to_v030_without_losing_history() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;

    let conn = open_store(&path)?;

    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    drop(conn);
    // Reopening an exact v0.3.0 store is a no-op, not a second migration.
    let conn = open_store(&path)?;
    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_concurrent_v020_migrators_converge_on_v030() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;

    let connections = (0..2)
        .map(|_| {
            let conn = Connection::open(&path)?;
            schema::configure_initializing_connection(&conn)?;
            let state = schema::load_ward_audit_schema_state(&conn)?;
            assert_eq!(
                state,
                coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020
            );
            Ok((conn, state))
        })
        .collect::<Result<Vec<_>>>()?;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let handles = connections
        .into_iter()
        .map(|(conn, state)| {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                schema::apply_ward_audit_schema_state(&conn, &state)
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("migrator thread panicked")?;
    }
    let conn = Connection::open(&path)?;
    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_stale_classification_is_reclassified_after_migration_error() -> Result<()> {
    // Another process finished every migration between this process's
    // classification and its migration: the guarded migration fails before
    // any mutation, and reclassification finds exact v0.3.0.
    for stale in [
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_LEGACY_V013,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
    ] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("coven.db");
        exact_v020_store_with_legacy_row(&path)?;
        drop(open_store(&path)?);
        let conn = Connection::open(&path)?;
        schema::configure_initializing_connection(&conn)?;

        schema::apply_ward_audit_schema_state(&conn, stale)?;

        assert!(
            conn.is_autocommit(),
            "a failed migration left a transaction open"
        );
        assert_legacy_ward_audit_row(&conn, None)?;
        assert_ward_audit_schema_state(
            &conn,
            coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
        )?;
    }
    Ok(())
}

#[test]
fn ward_audit_v030_migration_error_on_a_v020_store_is_not_masked() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    exact_v020_store_with_legacy_row(&path)?;
    let conn = Connection::open(&path)?;
    schema::configure_initializing_connection(&conn)?;
    conn.busy_timeout(std::time::Duration::ZERO)?;
    // Another writer holds the store, so the migration cannot begin.
    let holder = Connection::open(&path)?;
    holder.execute_batch("BEGIN IMMEDIATE")?;

    let error = schema::apply_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
    )
    .expect_err("a migration that did not run must not report success");

    assert!(
        format!("{error:#}").contains("ward_audit"),
        "unexpected error: {error:#}"
    );
    holder.execute_batch("ROLLBACK")?;
    drop(holder);
    assert!(conn.is_autocommit());
    assert_legacy_ward_audit_row(&conn, None)?;
    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
    )?;
    Ok(())
}

#[test]
fn ward_audit_unknown_schema_with_detail_fails_closed_and_preserves_history() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch(UNKNOWN_WARD_AUDIT_WITH_DETAIL_SQL)?;
    let detail = r#"{"legacy":true}"#;
    insert_legacy_ward_audit_row(&conn, Some(detail))?;
    drop(conn);

    let error = initialize_store(&path).expect_err("unknown schema must fail closed");

    assert!(
        error
            .to_string()
            .contains("unsupported ward_audit schema fingerprint"),
        "unexpected error: {error:#}"
    );
    let conn = Connection::open(&path)?;
    assert_legacy_ward_audit_row(&conn, Some(detail))?;
    Ok(())
}

#[test]
fn ward_audit_current_schema_ignores_obsolete_component_metadata() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    let conn = open_store(&path)?;
    conn.execute_batch(
        "CREATE TABLE ward_schema_meta (
                component TEXT PRIMARY KEY NOT NULL,
                version INTEGER NOT NULL
             );
             INSERT INTO ward_schema_meta (component, version)
             VALUES ('ward_audit', 21);",
    )?;
    drop(conn);

    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;

    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_current_fingerprint_is_idempotent_across_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    drop(open_store(&path)?);

    let conn = open_store(&path)?;

    assert_ward_audit_schema_state(
        &conn,
        coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
    )?;
    Ok(())
}

#[test]
fn ward_audit_unknown_schema_fails_closed_without_rebuild() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.db");
    let conn = Connection::open(&path)?;
    conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)?;
    conn.execute_batch("ALTER TABLE ward_audit ADD COLUMN unexpected TEXT")?;
    drop(conn);

    let error = initialize_store(&path).expect_err("schema drift must fail closed");

    assert!(
        error
            .to_string()
            .contains("unsupported ward_audit schema fingerprint"),
        "unexpected error: {error:#}"
    );
    let conn = Connection::open(&path)?;
    let unexpected_column_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info('ward_audit', 'main')
             WHERE name = 'unexpected'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(unexpected_column_count, 1);
    Ok(())
}

#[test]
fn ward_audit_unrecognized_fingerprint_state_names_the_value() {
    let conn = Connection::open_in_memory().expect("in-memory database should open");

    let error = schema::apply_ward_audit_schema_state(&conn, "future_v999")
        .expect_err("unrecognized fingerprint state must fail closed");

    assert!(
        error.to_string().contains("future_v999"),
        "unexpected error: {error:#}"
    );
}
