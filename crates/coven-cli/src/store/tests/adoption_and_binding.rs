use super::*;

// -------------------------------------------------------------------------
// execution_binding_json tests (Task 2, #728)
// -------------------------------------------------------------------------

pub(super) fn digest_fixture(byte: char) -> String {
    format!("sha256:{}", byte.to_string().repeat(64))
}

/// A single canonical valid binding, reused across round-trip tests so
/// raw-byte comparisons stay stable.
pub(super) fn execution_binding_fixture() -> crate::execution_binding::ExecutionBinding {
    crate::execution_binding::ExecutionBinding {
        contract: crate::execution_binding::CONTRACT.to_string(),
        principal_ref: "principal:operator".to_string(),
        familiar_id: "sage".to_string(),
        familiar_snapshot_digest: digest_fixture('a'),
        project_digest: digest_fixture('b'),
        graph_id: "graph-1".to_string(),
        node_id: "node-1".to_string(),
        attempt_id: "attempt-1".to_string(),
        request_digest: digest_fixture('c'),
        policy_revision: "policy:7".to_string(),
        expires_at: "2099-01-01T00:00:00Z".to_string(),
        parent: None,
        delegation_digest: None,
    }
}

pub(super) fn execution_binding_with_attempt(
    attempt_id: &str,
) -> crate::execution_binding::ExecutionBinding {
    let mut binding = execution_binding_fixture();
    binding.attempt_id = attempt_id.to_string();
    binding
}

pub(super) fn request_adoption_fixture(
    key: &str,
    request_digest: &str,
) -> crate::request_adoption::RequestAdoption {
    crate::request_adoption::RequestAdoption {
        contract: crate::request_adoption::CONTRACT.to_string(),
        key: key.to_string(),
        request_digest: request_digest.to_string(),
    }
}

fn create_pre_o3_store(
    path: &Path,
    sessions: &[(
        &str,
        Option<crate::execution_binding::ExecutionBinding>,
        &str,
    )],
) -> Result<()> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
             CREATE TABLE sessions (
                 id TEXT PRIMARY KEY NOT NULL,
                 project_root TEXT NOT NULL,
                 harness TEXT NOT NULL,
                 title TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 execution_binding_json TEXT
             );
             CREATE TABLE events (
                 id TEXT PRIMARY KEY NOT NULL,
                 session_id TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 payload_json TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE CASCADE
             );",
    )?;
    for (id, binding, created_at) in sessions {
        let binding_json = binding.as_ref().map(serde_json::to_string).transpose()?;
        conn.execute(
            "INSERT INTO sessions (
                    id, project_root, harness, title, status, created_at, updated_at,
                    execution_binding_json
                 ) VALUES (?1, '/project', 'codex', ?1, 'created', ?2, ?2, ?3)",
            params![id, created_at, binding_json],
        )?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RawAdoptionSnapshot {
    id: String,
    adoption_key: Option<String>,
    contract: Option<String>,
    operation: String,
    request_digest: String,
    session_id: String,
    execution_binding_json: String,
    principal_ref: Option<String>,
    project_digest: Option<String>,
    graph_id: Option<String>,
    node_id: Option<String>,
    attempt_id: Option<String>,
    adopted_at: String,
}

fn raw_adoption_rows(conn: &Connection) -> Result<Vec<RawAdoptionSnapshot>> {
    let mut statement = conn.prepare(
        "SELECT
                id, adoption_key, contract, operation, request_digest, session_id,
                execution_binding_json, principal_ref, project_digest, graph_id,
                node_id, attempt_id, adopted_at
             FROM request_adoptions
             ORDER BY session_id, operation, id",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(RawAdoptionSnapshot {
                id: row.get(0)?,
                adoption_key: row.get(1)?,
                contract: row.get(2)?,
                operation: row.get(3)?,
                request_digest: row.get(4)?,
                session_id: row.get(5)?,
                execution_binding_json: row.get(6)?,
                principal_ref: row.get(7)?,
                project_digest: row.get(8)?,
                graph_id: row.get(9)?,
                node_id: row.get(10)?,
                attempt_id: row.get(11)?,
                adopted_at: row.get(12)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)?;
    Ok(rows)
}

fn event_foreign_keys(conn: &Connection) -> Result<Vec<(String, String, String, String)>> {
    let mut statement = conn.prepare("PRAGMA foreign_key_list(events)")?;
    let foreign_keys = statement
        .query_map([], |row| {
            Ok((row.get(2)?, row.get(3)?, row.get(4)?, row.get(6)?))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(anyhow::Error::from)?;
    Ok(foreign_keys)
}

fn assert_event_adoption_foreign_key(conn: &Connection) -> Result<()> {
    let foreign_keys = event_foreign_keys(conn)?;
    assert!(
        foreign_keys.contains(&(
            "request_adoptions".to_string(),
            "request_adoption_id".to_string(),
            "id".to_string(),
            "RESTRICT".to_string(),
        )),
        "events adoption foreign key missing: {foreign_keys:?}"
    );
    assert!(
        foreign_keys.contains(&(
            "sessions".to_string(),
            "session_id".to_string(),
            "id".to_string(),
            "CASCADE".to_string(),
        )),
        "events session foreign key missing: {foreign_keys:?}"
    );
    Ok(())
}

/// `request_adoptions_session` must exist as a plain, non-unique index
/// over every row (launch and input) so retention lookups can seek
/// instead of scanning the append-only ledger. It must not introduce any
/// new uniqueness constraint; `request_adoptions_launch_session` remains
/// the sole (partial, launch-only) unique index on this column.
fn assert_request_adoptions_session_index_is_non_unique(conn: &Connection) -> Result<()> {
    let mut statement = conn.prepare("PRAGMA index_list(request_adoptions)")?;
    let mut found = false;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, i64>(2)?))
    })?;
    for row in rows {
        let (name, unique) = row?;
        if name == "request_adoptions_session" {
            found = true;
            assert_eq!(
                unique, 0,
                "request_adoptions_session must not be a unique index"
            );
        }
    }
    assert!(found, "request_adoptions_session index is missing");
    Ok(())
}

fn assert_sql_error_contains(result: rusqlite::Result<usize>, expected: &str) {
    let error = result.expect_err("raw SQL mutation must fail");
    assert!(
        error.to_string().contains(expected),
        "expected {expected:?}, got {error}"
    );
}

#[test]
fn request_adoptions_fresh_schema_has_required_constraints() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("fresh.sqlite3");
    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;

    let table_sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master
             WHERE type = 'table' AND name = 'request_adoptions'",
        [],
        |row| row.get(0),
    )?;
    let compact = table_sql.split_whitespace().collect::<Vec<_>>().join(" ");
    for required in [
        "id TEXT PRIMARY KEY NOT NULL",
        "operation TEXT NOT NULL CHECK (operation IN ('launch', 'input'))",
        "FOREIGN KEY (session_id) REFERENCES sessions(id) ON DELETE RESTRICT",
        "adoption_key IS NULL AND contract IS NULL AND operation = 'launch'",
        "adoption_key IS NOT NULL AND contract IS NOT NULL",
        "operation = 'input'",
        "attempt_id IS NULL",
    ] {
        assert!(
            compact.contains(required),
            "missing schema fragment {required:?}: {compact}"
        );
    }

    let schema_objects = {
        let mut statement = conn.prepare(
            "SELECT name FROM sqlite_master
                 WHERE type IN ('index', 'trigger')
                 ORDER BY name",
        )?;
        let names = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        names
    };
    for required in [
        "request_adoptions_key",
        "request_adoptions_launch_attempt",
        "request_adoptions_launch_session",
        "request_adoptions_session",
        "events_request_adoption",
        "events_request_adoption_integrity",
        "events_request_adoption_update_integrity",
        "events_request_adoption_no_rebind",
        "request_adoptions_no_update",
        "request_adoptions_no_delete",
        "request_adoptions_no_replace",
    ] {
        assert!(
            schema_objects.iter().any(|name| name == required),
            "missing schema object {required}: {schema_objects:?}"
        );
    }
    assert_request_adoptions_session_index_is_non_unique(&conn)?;

    assert!(table_columns(&conn, "events")?
        .iter()
        .any(|column| column == "request_adoption_id"));
    assert_event_adoption_foreign_key(&conn)?;
    assert_eq!(
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?,
        1
    );
    assert_eq!(
        conn.query_row("PRAGMA recursive_triggers", [], |row| row.get::<_, i64>(0))?,
        1,
        "recursive_triggers must be ON so REPLACE's implicit rowid delete \
             still fires request_adoptions_no_delete"
    );

    let mut session = session_record("bound", "2026-08-15T00:00:00Z");
    session.execution_binding = Some(execution_binding_fixture());
    insert_session(&conn, &session)?;
    let raw = serde_json::to_string(&execution_binding_fixture())?;
    assert!(conn
        .execute(
            "INSERT INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'bad-operation', 'key', ?1, 'delete', ?2, 'bound', ?3,
                    NULL, NULL, NULL, NULL, NULL, '2026-08-15T00:00:00Z'
                 )",
            params![crate::request_adoption::CONTRACT, digest_fixture('c'), raw],
        )
        .is_err());
    assert!(conn
        .execute(
            "INSERT INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'bad-input', NULL, NULL, 'input', ?1, 'bound', ?2,
                    NULL, NULL, NULL, NULL, NULL, '2026-08-15T00:00:00Z'
                 )",
            params![digest_fixture('d'), raw],
        )
        .is_err());
    Ok(())
}

#[test]
fn every_store_connection_helper_enables_recursive_triggers() -> Result<()> {
    // Every connection path (initializing, runtime writable, read-only,
    // and the writable path reopened after the store already exists)
    // must apply `PRAGMA recursive_triggers = ON`. Without it on any one
    // path, a raw `INSERT OR REPLACE` / `REPLACE INTO` reaching that
    // connection could bypass `request_adoptions_no_delete` via the
    // hidden-rowid conflict path.
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("recursive-triggers.sqlite3");

    fn recursive_triggers_enabled(conn: &Connection) -> Result<bool> {
        Ok(conn.query_row("PRAGMA recursive_triggers", [], |row| row.get::<_, i64>(0))? == 1)
    }

    // `open_store` initializes the schema (configure_initializing_connection)
    // and then hands back a runtime writable connection.
    let opened = open_store(&path)?;
    assert!(recursive_triggers_enabled(&opened)?);
    drop(opened);

    // `open_initialized_store` is the ordinary per-request writable path.
    let initialized = open_initialized_store(&path)?;
    assert!(recursive_triggers_enabled(&initialized)?);
    drop(initialized);

    // `open_existing_store_read_only` is the read-only path used by
    // reporting/inspection commands.
    let read_only = open_existing_store_read_only(&path)?.expect("store exists");
    assert!(recursive_triggers_enabled(&read_only)?);
    drop(read_only);

    // `open_existing_store_writable` is the writable path reopened
    // against a store that already exists.
    let writable = open_existing_store_writable(&path)?.expect("store exists");
    assert!(recursive_triggers_enabled(&writable)?);
    drop(writable);

    Ok(())
}

#[test]
fn request_adoptions_migrate_every_bound_session_once() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pre-o3.sqlite3");
    let first = execution_binding_fixture();
    let second = execution_binding_with_attempt("attempt-2");
    create_pre_o3_store(
        &path,
        &[
            ("bound-1", Some(first.clone()), "2026-08-01T00:00:00Z"),
            ("unbound", None, "2026-08-01T00:00:01Z"),
            ("bound-2", Some(second.clone()), "2026-08-01T00:00:02Z"),
        ],
    )?;

    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;
    let rows = raw_adoption_rows(&conn)?;
    assert_eq!(rows.len(), 2);
    assert_request_adoptions_session_index_is_non_unique(&conn)?;
    for (row, binding, created_at) in [
        (&rows[0], &first, "2026-08-01T00:00:00Z"),
        (&rows[1], &second, "2026-08-01T00:00:02Z"),
    ] {
        assert_eq!(row.adoption_key, None);
        assert_eq!(row.contract, None);
        assert_eq!(row.operation, "launch");
        assert_eq!(row.request_digest, binding.request_digest);
        assert_eq!(row.execution_binding_json, serde_json::to_string(binding)?);
        assert_eq!(row.principal_ref.as_deref(), Some(&*binding.principal_ref));
        assert_eq!(
            row.project_digest.as_deref(),
            Some(&*binding.project_digest)
        );
        assert_eq!(row.graph_id.as_deref(), Some(&*binding.graph_id));
        assert_eq!(row.node_id.as_deref(), Some(&*binding.node_id));
        assert_eq!(row.attempt_id.as_deref(), Some(&*binding.attempt_id));
        assert_eq!(row.adopted_at, created_at);
        uuid::Uuid::parse_str(&row.id)?;
    }
    assert_eq!(rows[0].session_id, "bound-1");
    assert_eq!(rows[1].session_id, "bound-2");
    assert_event_adoption_foreign_key(&conn)?;
    drop(conn);

    initialize_store(&path)?;
    let reopened = open_initialized_store(&path)?;
    assert_eq!(raw_adoption_rows(&reopened)?, rows);
    assert_event_adoption_foreign_key(&reopened)?;
    assert_request_adoptions_session_index_is_non_unique(&reopened)?;
    Ok(())
}

#[test]
fn request_adoptions_repeated_migration_repairs_only_missing_reservations() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("pre-o3-repeated.sqlite3");
    let first = execution_binding_fixture();
    let second = execution_binding_with_attempt("attempt-2");
    let third = execution_binding_with_attempt("attempt-3");
    create_pre_o3_store(
        &path,
        &[
            ("bound-1", Some(first), "2026-08-01T00:00:00Z"),
            ("bound-2", Some(second.clone()), "2026-08-01T00:00:01Z"),
            ("bound-3", Some(third), "2026-08-01T00:00:02Z"),
        ],
    )?;
    initialize_store(&path)?;

    {
        let conn = open_initialized_store(&path)?;
        conn.execute_batch(
            "-- This fixture exercises pre-O4 repair. Modern initialization also
                 -- installs O4, so remove that synthetic layer before preparing
                 -- the historical schema. An actual O4 store cannot discard or
                 -- reconstruct retained discovery evidence after such deletion.
                 DROP TRIGGER o4_adoption_guard;
                 DROP TRIGGER o4_adoption_index;
                 DROP TABLE adoption_resolution_entries;
                 DROP TABLE adoption_exclusions;
                 DROP TABLE adoption_resolution_authority;
                 DROP TRIGGER request_adoptions_no_update;
                 DROP TRIGGER request_adoptions_no_delete;
                 DELETE FROM request_adoptions WHERE session_id IN ('bound-2', 'bound-3');",
        )?;
        conn.execute(
            "INSERT INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'keyed-bound-2', 'launch:keyed-2', ?1, 'launch', ?2, 'bound-2',
                    ?3, ?4, ?5, ?6, ?7, ?8, '2026-08-02T00:00:00Z'
                 )",
            params![
                crate::request_adoption::CONTRACT,
                &second.request_digest,
                serde_json::to_string(&second)?,
                &second.principal_ref,
                &second.project_digest,
                &second.graph_id,
                &second.node_id,
                &second.attempt_id,
            ],
        )?;
    }

    let before = {
        let conn = open_initialized_store(&path)?;
        let rows = raw_adoption_rows(&conn)?;
        assert_eq!(rows.len(), 2);
        assert_event_adoption_foreign_key(&conn)?;
        assert_request_adoptions_session_index_is_non_unique(&conn)?;
        rows
    };
    initialize_store(&path)?;
    let after = {
        let conn = open_initialized_store(&path)?;
        let rows = raw_adoption_rows(&conn)?;
        assert_eq!(rows.len(), 3);
        assert_event_adoption_foreign_key(&conn)?;
        assert_request_adoptions_session_index_is_non_unique(&conn)?;
        rows
    };
    for existing in &before {
        assert!(
            after.contains(existing),
            "initialization modified existing row {existing:?}: {after:?}"
        );
    }
    let repaired = after
        .iter()
        .find(|row| row.session_id == "bound-3")
        .expect("missing reservation must be repaired");
    assert_eq!(repaired.adoption_key, None);
    assert_eq!(repaired.adopted_at, "2026-08-01T00:00:02Z");
    let keyed = after
        .iter()
        .find(|row| row.session_id == "bound-2")
        .expect("keyed row must survive");
    assert_eq!(keyed.id, "keyed-bound-2");
    assert_eq!(keyed.adopted_at, "2026-08-02T00:00:00Z");

    initialize_store(&path)?;
    let reopened = open_initialized_store(&path)?;
    assert_eq!(raw_adoption_rows(&reopened)?, after);
    assert_event_adoption_foreign_key(&reopened)?;
    assert_request_adoptions_session_index_is_non_unique(&reopened)?;
    Ok(())
}

#[test]
fn request_adoptions_session_lookup_uses_index_not_full_scan() -> Result<()> {
    // Regression test for the retention preflight / ON DELETE RESTRICT
    // foreign key check holding SQLite writer time proportional to the
    // size of the append-only `request_adoptions` ledger. Build a
    // realistically sized ledger of unrelated input adoptions (the
    // partial unique `request_adoptions_launch_session` index does not
    // cover `operation = 'input'` rows) plus a single target session and
    // assert the exact retention query plans through
    // `request_adoptions_session` rather than scanning the table.
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let binding = execution_binding_fixture();

    const NOISE_ROWS: usize = 500;
    for i in 0..NOISE_ROWS {
        let session_id = format!("noise-session-{i}");
        let mut session = session_record(&session_id, "2026-08-01T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
        insert_input_adoption(
            &conn,
            &format!("noise-adoption-{i}"),
            &session_id,
            &request_adoption_fixture(&format!("noise-key-{i}"), &digest_fixture('c')),
            &binding,
            "2026-08-01T00:00:00Z",
        )?;
    }

    let target_session_id = "target-session";
    let mut target = session_record(target_session_id, "2026-08-01T00:00:00Z");
    target.execution_binding = Some(binding.clone());
    insert_session(&conn, &target)?;
    insert_input_adoption(
        &conn,
        "target-adoption",
        target_session_id,
        &request_adoption_fixture("target-key", &digest_fixture('c')),
        &binding,
        "2026-08-01T00:00:00Z",
    )?;

    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM request_adoptions", [], |row| row
            .get::<_, i64>(0),)?,
        (NOISE_ROWS + 1) as i64,
        "test fixture must build a realistically sized append-only ledger"
    );

    // The exact query used by `session_has_request_adoption` (retention
    // preflight, exercised on every session delete via the `sessions(id)`
    // ON DELETE RESTRICT foreign key check).
    let mut statement = conn.prepare(
        "EXPLAIN QUERY PLAN \
             SELECT EXISTS(SELECT 1 FROM request_adoptions WHERE session_id=?1)",
    )?;
    let plan: Vec<String> = statement
        .query_map([target_session_id], |row| row.get::<_, String>(3))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(!plan.is_empty(), "query plan must not be empty");
    let plan_text = plan.join(" | ").to_ascii_uppercase();

    assert!(
        plan_text.contains("REQUEST_ADOPTIONS_SESSION"),
        "retention lookup must use the request_adoptions_session index: {plan_text}"
    );
    assert!(
        !plan_text.contains("SCAN REQUEST_ADOPTIONS")
            && !plan_text.contains("SCAN TABLE REQUEST_ADOPTIONS"),
        "retention lookup must not fall back to a full table scan: {plan_text}"
    );

    // The production helper must observe the same result the query plan
    // was checked against, for both a bound and an unbound session.
    assert!(session_has_request_adoption(&conn, target_session_id)?);
    assert!(!session_has_request_adoption(
        &conn,
        "never-adopted-session"
    )?);

    Ok(())
}

#[test]
fn request_adoptions_duplicate_historical_attempt_scope_fails_startup() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("duplicate-pre-o3.sqlite3");
    let binding = execution_binding_fixture();
    let request_digest = binding.request_digest.clone();
    create_pre_o3_store(
        &path,
        &[
            ("bound-1", Some(binding.clone()), "2026-08-01T00:00:00Z"),
            ("bound-2", Some(binding), "2026-08-01T00:00:01Z"),
        ],
    )?;

    let error = initialize_store(&path).expect_err("duplicate scope must fail startup");
    let rendered = format!("{error:#}");
    // The `request_adoptions_no_replace` trigger checks retained identity
    // conflicts before SQLite's unique-index constraint check runs, so it
    // is what now raises for this duplicate attempt scope.
    assert!(
        rendered.contains("request adoptions are retained"),
        "unexpected error: {rendered}"
    );
    // O3 forbids leaking ledger session IDs, digests, or bindings into
    // diagnostics: the migration failure context must stay static.
    assert!(
        rendered.contains("failed to migrate historical request adoption"),
        "unexpected error: {rendered}"
    );
    for sensitive in ["bound-1", "bound-2", request_digest.as_str()] {
        assert!(
            !rendered.contains(sensitive),
            "error must not leak {sensitive}: {rendered}"
        );
    }
    {
        let conn = Connection::open(&path)?;
        assert!(!sqlite_object_exists(&conn, "table", "request_adoptions")?);
        assert!(!table_columns(&conn, "events")?
            .iter()
            .any(|column| column == "request_adoption_id"));
        assert_eq!(
            event_foreign_keys(&conn)?,
            vec![(
                "sessions".to_string(),
                "session_id".to_string(),
                "id".to_string(),
                "CASCADE".to_string()
            )]
        );
    }

    let repaired = execution_binding_with_attempt("attempt-repaired");
    {
        let conn = Connection::open(&path)?;
        conn.execute(
            "UPDATE sessions SET execution_binding_json = ?1 WHERE id = 'bound-2'",
            [serde_json::to_string(&repaired)?],
        )?;
    }
    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;
    assert_eq!(raw_adoption_rows(&conn)?.len(), 2);
    assert_event_adoption_foreign_key(&conn)?;
    Ok(())
}

#[test]
fn request_adoptions_migration_rolls_back_on_corrupt_binding() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("corrupt-pre-o3.sqlite3");
    create_pre_o3_store(
        &path,
        &[(
            "bound-corrupt",
            Some(execution_binding_fixture()),
            "2026-08-01T00:00:00Z",
        )],
    )?;
    {
        let conn = Connection::open(&path)?;
        conn.execute(
            "UPDATE sessions SET execution_binding_json = '{not-json'
                 WHERE id = 'bound-corrupt'",
            [],
        )?;
    }

    let error = initialize_store(&path).expect_err("corrupt binding must fail startup");
    assert!(
        format!("{error:#}").contains("execution binding"),
        "unexpected error: {error:#}"
    );
    {
        let conn = Connection::open(&path)?;
        assert!(!sqlite_object_exists(&conn, "table", "request_adoptions")?);
        assert!(!table_columns(&conn, "events")?
            .iter()
            .any(|column| column == "request_adoption_id"));
        assert_eq!(event_foreign_keys(&conn)?.len(), 1);
    }

    {
        let conn = Connection::open(&path)?;
        conn.execute(
            "UPDATE sessions SET execution_binding_json = ?1
                 WHERE id = 'bound-corrupt'",
            [serde_json::to_string(&execution_binding_fixture())?],
        )?;
    }
    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;
    assert_eq!(raw_adoption_rows(&conn)?.len(), 1);
    assert_event_adoption_foreign_key(&conn)?;
    Ok(())
}

#[test]
fn request_adoptions_strict_readback_rejects_corrupt_rows() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("strict.sqlite3");
    let conn = open_store(&path)?;
    let binding = execution_binding_fixture();
    for (index, key) in [
        "corrupt-contract",
        "corrupt-operation",
        "corrupt-digest",
        "corrupt-binding-json",
        "corrupt-binding-bytes",
        "corrupt-nullability",
        "corrupt-input-scope",
        "corrupt-session-binding",
    ]
    .into_iter()
    .enumerate()
    {
        let session_id = format!("strict-session-{index}");
        let mut session = session_record(&session_id, "2026-08-15T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
        let request = request_adoption_fixture(key, &digest_fixture('d'));
        insert_input_adoption(
            &conn,
            &format!("strict-adoption-{index}"),
            &session_id,
            &request,
            &binding,
            "2026-08-15T00:00:00Z",
        )?;
    }
    conn.execute_batch(
        "DROP TRIGGER request_adoptions_no_update;
             DROP TRIGGER request_adoptions_no_delete;
             PRAGMA ignore_check_constraints = ON;",
    )?;
    conn.execute(
        "UPDATE request_adoptions SET contract = 'psyche.request_adoption.v0'
             WHERE adoption_key = 'corrupt-contract'",
        [],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET operation = 'deliver'
             WHERE adoption_key = 'corrupt-operation'",
        [],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET request_digest = ?1
             WHERE adoption_key = 'corrupt-digest'",
        [format!("sha256:{}", "A".repeat(64))],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET execution_binding_json = '{not-json'
             WHERE adoption_key = 'corrupt-binding-json'",
        [],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET execution_binding_json = execution_binding_json || ' '
             WHERE adoption_key = 'corrupt-binding-bytes'",
        [],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET contract = NULL
             WHERE adoption_key = 'corrupt-nullability'",
        [],
    )?;
    conn.execute(
        "UPDATE request_adoptions SET principal_ref = 'principal:operator'
             WHERE adoption_key = 'corrupt-input-scope'",
        [],
    )?;
    conn.execute(
        "UPDATE sessions SET execution_binding_json = ?1
             WHERE id = 'strict-session-7'",
        [serde_json::to_string(&execution_binding_with_attempt(
            "other-attempt",
        ))?],
    )?;
    conn.execute_batch("PRAGMA ignore_check_constraints = OFF;")?;

    for (index, key) in [
        "corrupt-contract",
        "corrupt-operation",
        "corrupt-digest",
        "corrupt-binding-json",
        "corrupt-binding-bytes",
        "corrupt-nullability",
        "corrupt-input-scope",
        "corrupt-session-binding",
    ]
    .into_iter()
    .enumerate()
    {
        let request = request_adoption_fixture(key, &digest_fixture('d'));
        let error = resolve_input_adoption(
            &conn,
            &format!("strict-session-{index}"),
            &request,
            &binding,
        )
        .expect_err("corrupt adoption must be an internal store error");
        assert!(
            format!("{error:#}").contains("invalid stored request adoption"),
            "unexpected error for {key}: {error:#}"
        );
    }
    Ok(())
}

#[test]
fn request_adoptions_raw_update_and_delete_are_rejected() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("immutable.sqlite3"))?;
    let binding = execution_binding_fixture();
    let mut session = session_record("immutable-session", "2026-08-15T00:00:00Z");
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;
    let request = request_adoption_fixture("immutable-key", &binding.request_digest);
    insert_launch_adoption(
        &conn,
        "immutable-adoption",
        "immutable-session",
        &request,
        &binding,
        "2026-08-15T00:00:00Z",
    )?;
    let before = raw_adoption_rows(&conn)?;

    assert_sql_error_contains(
        conn.execute(
            "UPDATE request_adoptions SET adopted_at = '2099-01-01T00:00:00Z'
                 WHERE id = 'immutable-adoption'",
            [],
        ),
        "request adoptions are immutable",
    );
    assert_sql_error_contains(
        conn.execute(
            "DELETE FROM request_adoptions WHERE id = 'immutable-adoption'",
            [],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);
    Ok(())
}

#[test]
fn request_adoptions_raw_replace_cannot_bypass_retention() -> Result<()> {
    // `INSERT OR REPLACE` / `REPLACE INTO` resolve a conflicting unique
    // index by deleting the old row first; when `recursive_triggers` is
    // off that implicit delete does not fire `request_adoptions_no_delete`.
    // The `request_adoptions_no_replace` BEFORE INSERT trigger must abort
    // before any such delete can happen, for every retained identity:
    // existing id, existing adoption_key, existing launch attempt scope,
    // and existing launch session_id.
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("replace-immutable.sqlite3"))?;
    let binding = execution_binding_fixture();
    let mut session = session_record("replace-session", "2026-08-15T00:00:00Z");
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;
    let other_binding = execution_binding_with_attempt("other-attempt");
    let mut other_session = session_record("replace-session-2", "2026-08-15T00:00:00Z");
    other_session.execution_binding = Some(other_binding.clone());
    insert_session(&conn, &other_session)?;

    let request = request_adoption_fixture("replace-key", &binding.request_digest);
    insert_launch_adoption(
        &conn,
        "replace-adoption",
        "replace-session",
        &request,
        &binding,
        "2026-08-15T00:00:00Z",
    )?;
    let before = raw_adoption_rows(&conn)?;
    assert_eq!(before.len(), 1);

    let other_binding_json = serde_json::to_string(&other_binding)?;
    let binding_json = serde_json::to_string(&binding)?;

    // Same primary-key `INSERT OR REPLACE`: must not delete-then-reinsert.
    assert_sql_error_contains(
        conn.execute(
            "INSERT OR REPLACE INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'replace-adoption', 'replace-key', ?1, 'launch', ?2, 'replace-session', ?3,
                    ?4, ?5, ?6, ?7, ?8, '2099-01-01T00:00:00Z'
                 )",
            params![
                crate::request_adoption::CONTRACT,
                digest_fixture('f'),
                other_binding_json,
                other_binding.principal_ref,
                other_binding.project_digest,
                other_binding.graph_id,
                other_binding.node_id,
                other_binding.attempt_id,
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    // `REPLACE INTO` is sugar for `INSERT OR REPLACE`; same primary key.
    assert_sql_error_contains(
        conn.execute(
            "REPLACE INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'replace-adoption', 'replace-key', ?1, 'launch', ?2, 'replace-session', ?3,
                    ?4, ?5, ?6, ?7, ?8, '2099-01-01T00:00:00Z'
                 )",
            params![
                crate::request_adoption::CONTRACT,
                digest_fixture('f'),
                other_binding_json,
                other_binding.principal_ref,
                other_binding.project_digest,
                other_binding.graph_id,
                other_binding.node_id,
                other_binding.attempt_id,
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    // Different id, but the `adoption_key` collides with the retained
    // row's key: must not silently replace it.
    assert_sql_error_contains(
            conn.execute(
                "INSERT OR REPLACE INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'replace-adoption-by-key', 'replace-key', ?1, 'launch', ?2, 'replace-session-2', ?3,
                    ?4, ?5, ?6, ?7, ?8, '2099-01-01T00:00:00Z'
                 )",
                params![
                    crate::request_adoption::CONTRACT,
                    digest_fixture('f'),
                    other_binding_json,
                    other_binding.principal_ref,
                    other_binding.project_digest,
                    other_binding.graph_id,
                    other_binding.node_id,
                    other_binding.attempt_id,
                ],
            ),
            "request adoptions are retained",
        );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    // Different id, no adoption_key collision, but the same launch
    // five-field attempt scope: must not silently replace it.
    assert_sql_error_contains(
        conn.execute(
            "REPLACE INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'replace-adoption-by-scope', NULL, NULL, 'launch', ?1, 'replace-session-2', ?2,
                    ?3, ?4, ?5, ?6, ?7, '2099-01-01T00:00:00Z'
                 )",
            params![
                digest_fixture('f'),
                binding_json,
                binding.principal_ref,
                binding.project_digest,
                binding.graph_id,
                binding.node_id,
                binding.attempt_id,
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    // Different id, no key or scope collision, but the same launch
    // session_id: must not silently replace it.
    assert_sql_error_contains(
        conn.execute(
            "REPLACE INTO request_adoptions (
                    id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    'replace-adoption-by-session', NULL, NULL, 'launch', ?1, 'replace-session', ?2,
                    ?3, ?4, ?5, ?6, ?7, '2099-01-01T00:00:00Z'
                 )",
            params![
                digest_fixture('f'),
                other_binding_json,
                other_binding.principal_ref,
                other_binding.project_digest,
                other_binding.graph_id,
                "different-node",
                "different-attempt",
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    // Hidden-rowid bypass: `request_adoptions` is a rowid table, so a raw
    // REPLACE can target the retained row's hidden `rowid` directly while
    // supplying entirely fresh logical identities (fresh id, no
    // adoption_key, a fresh launch scope, and a fresh session). None of
    // the `request_adoptions_no_replace` logical WHEN clauses match, so
    // only `recursive_triggers = ON` firing `request_adoptions_no_delete`
    // on the implicit conflict-resolution delete stops the retained row
    // from being silently deleted and replaced.
    let original_rowid: i64 = conn.query_row(
        "SELECT rowid FROM request_adoptions WHERE id = 'replace-adoption'",
        [],
        |row| row.get(0),
    )?;
    let rowid_bypass_binding = execution_binding_with_attempt("rowid-bypass-attempt");
    let mut rowid_bypass_session =
        session_record("replace-session-rowid-bypass", "2026-08-15T00:00:00Z");
    rowid_bypass_session.execution_binding = Some(rowid_bypass_binding.clone());
    insert_session(&conn, &rowid_bypass_session)?;
    let rowid_bypass_binding_json = serde_json::to_string(&rowid_bypass_binding)?;

    assert_sql_error_contains(
        conn.execute(
            "INSERT OR REPLACE INTO request_adoptions (
                    rowid, id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    ?1, 'rowid-bypass-insert', NULL, NULL, 'launch', ?2,
                    'replace-session-rowid-bypass', ?3, ?4, ?5, ?6, ?7, ?8, '2099-01-01T00:00:00Z'
                 )",
            params![
                original_rowid,
                digest_fixture('g'),
                rowid_bypass_binding_json,
                rowid_bypass_binding.principal_ref,
                rowid_bypass_binding.project_digest,
                rowid_bypass_binding.graph_id,
                rowid_bypass_binding.node_id,
                rowid_bypass_binding.attempt_id,
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);

    assert_sql_error_contains(
        conn.execute(
            "REPLACE INTO request_adoptions (
                    rowid, id, adoption_key, contract, operation, request_digest, session_id,
                    execution_binding_json, principal_ref, project_digest, graph_id,
                    node_id, attempt_id, adopted_at
                 ) VALUES (
                    ?1, 'rowid-bypass-replace', NULL, NULL, 'launch', ?2,
                    'replace-session-rowid-bypass', ?3, ?4, ?5, ?6, ?7, ?8, '2099-01-01T00:00:00Z'
                 )",
            params![
                original_rowid,
                digest_fixture('g'),
                rowid_bypass_binding_json,
                rowid_bypass_binding.principal_ref,
                rowid_bypass_binding.project_digest,
                rowid_bypass_binding.graph_id,
                rowid_bypass_binding.node_id,
                rowid_bypass_binding.attempt_id,
            ],
        ),
        "request adoptions are retained",
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);
    Ok(())
}

#[test]
fn request_adoption_event_correlation_rejects_invalid_insert_and_rebind() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("event-correlation.sqlite3"))?;
    assert_eq!(
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?,
        1
    );
    assert_event_adoption_foreign_key(&conn)?;
    let first_binding = execution_binding_fixture();
    let second_binding = execution_binding_with_attempt("attempt-2");
    for (id, binding) in [
        ("event-session-1", &first_binding),
        ("event-session-2", &second_binding),
    ] {
        let mut session = session_record(id, "2026-08-15T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
    }
    insert_input_adoption(
        &conn,
        "input-adoption-1",
        "event-session-1",
        &request_adoption_fixture("input-key-1", &digest_fixture('d')),
        &first_binding,
        "2026-08-15T00:00:00Z",
    )?;
    insert_input_adoption(
        &conn,
        "input-adoption-2",
        "event-session-1",
        &request_adoption_fixture("input-key-2", &digest_fixture('e')),
        &first_binding,
        "2026-08-15T00:00:00Z",
    )?;
    insert_launch_adoption(
        &conn,
        "launch-adoption",
        "event-session-2",
        &request_adoption_fixture("launch-key", &second_binding.request_digest),
        &second_binding,
        "2026-08-15T00:00:00Z",
    )?;

    conn.execute(
        "INSERT INTO events (
                id, session_id, kind, payload_json, created_at, request_adoption_id
             ) VALUES (
                'event-valid', 'event-session-1', 'input', '{}',
                '2026-08-15T00:00:00Z', 'input-adoption-1'
             )",
        [],
    )?;
    conn.execute(
        "INSERT INTO events (id, session_id, kind, payload_json, created_at)
             VALUES (
                'event-null', 'event-session-1', 'input', '{}',
                '2026-08-15T00:00:00Z'
             )",
        [],
    )?;

    for (id, session_id, kind, adoption_id) in [
        (
            "event-wrong-session",
            "event-session-2",
            "input",
            "input-adoption-2",
        ),
        (
            "event-launch-adoption",
            "event-session-2",
            "input",
            "launch-adoption",
        ),
        (
            "event-wrong-kind",
            "event-session-1",
            "output",
            "input-adoption-2",
        ),
    ] {
        assert_sql_error_contains(
            conn.execute(
                "INSERT INTO events (
                        id, session_id, kind, payload_json, created_at, request_adoption_id
                     ) VALUES (?1, ?2, ?3, '{}', '2026-08-15T00:00:00Z', ?4)",
                params![id, session_id, kind, adoption_id],
            ),
            "invalid request adoption event correlation",
        );
    }
    assert!(
        conn.execute(
            "INSERT INTO events (
                    id, session_id, kind, payload_json, created_at, request_adoption_id
                 ) VALUES (
                    'event-duplicate', 'event-session-1', 'input', '{}',
                    '2026-08-15T00:00:00Z', 'input-adoption-1'
                 )",
            [],
        )
        .is_err(),
        "one adoption must correlate with at most one event"
    );

    for sql in [
        "UPDATE events SET request_adoption_id = 'input-adoption-2'
             WHERE id = 'event-valid'",
        "UPDATE events SET request_adoption_id = NULL WHERE id = 'event-valid'",
        "UPDATE events SET session_id = 'event-session-2' WHERE id = 'event-valid'",
        "UPDATE events SET kind = 'output' WHERE id = 'event-valid'",
        "UPDATE events SET request_adoption_id = 'input-adoption-2'
             WHERE id = 'event-null'",
    ] {
        assert_sql_error_contains(
            conn.execute(sql, []),
            "request adoption event correlation is immutable",
        );
    }
    assert_eq!(
        conn.execute(
            "UPDATE events SET request_adoption_id = request_adoption_id,
                    session_id = session_id, kind = kind
                 WHERE id = 'event-valid'",
            [],
        )?,
        1
    );
    Ok(())
}

#[test]
fn request_adoptions_survive_status_archive_summon_and_event_retention() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("retention.sqlite3");
    let conn = open_store(&path)?;
    let binding = execution_binding_fixture();
    let mut session = session_record("retained-session", "2026-08-01T00:00:00Z");
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;
    insert_launch_adoption(
        &conn,
        "retained-launch",
        "retained-session",
        &request_adoption_fixture("retained-launch-key", &binding.request_digest),
        &binding,
        "2026-08-01T00:00:00Z",
    )?;
    insert_input_adoption(
        &conn,
        "retained-input",
        "retained-session",
        &request_adoption_fixture("retained-input-key", &digest_fixture('d')),
        &binding,
        "2026-08-01T00:01:00Z",
    )?;
    conn.execute(
        "INSERT INTO events (
                id, session_id, kind, payload_json, created_at, request_adoption_id
             ) VALUES (
                'retained-event', 'retained-session', 'input', '{}',
                '2026-08-01T00:01:00Z', 'retained-input'
             )",
        [],
    )?;
    let before = raw_adoption_rows(&conn)?;

    update_session_status(
        &conn,
        "retained-session",
        "completed",
        Some(0),
        "2026-08-01T00:02:00Z",
    )?;
    archive_session(&conn, "retained-session", "2026-08-01T00:03:00Z")?;
    summon_session(&conn, "retained-session", "2026-08-01T00:04:00Z")?;
    assert_eq!(
        prune_events_older_than_bounded(&conn, "2026-08-02T00:00:00Z", 10)?,
        1
    );
    assert_eq!(raw_adoption_rows(&conn)?, before);
    drop(conn);

    initialize_store(&path)?;
    let reopened = open_initialized_store(&path)?;
    assert_eq!(raw_adoption_rows(&reopened)?, before);
    assert_event_adoption_foreign_key(&reopened)?;
    Ok(())
}

fn assert_adoption_conflict(resolution: AdoptionResolution, expected_field: &'static str) {
    match resolution {
        AdoptionResolution::Conflict { field } => assert_eq!(field, expected_field),
        other => panic!("expected conflict at {expected_field}, got {other:?}"),
    }
}

fn assert_adoption_replay(
    resolution: AdoptionResolution,
    expected_adoption_id: &str,
    expected_session: &SessionRecord,
) {
    match resolution {
        AdoptionResolution::Replay {
            adoption_id,
            session,
        } => {
            assert_eq!(adoption_id, expected_adoption_id);
            assert_eq!(&session, expected_session);
        }
        other => panic!("expected replay, got {other:?}"),
    }
}

#[test]
fn request_adoptions_exact_launch_and_input_replay() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("exact-replay.sqlite3"))?;
    let launch_binding = execution_binding_fixture();
    let input_binding = execution_binding_with_attempt("input-session-attempt");
    let mut launch_session = session_record("launch-session", "2026-08-15T00:00:00Z");
    launch_session.execution_binding = Some(launch_binding.clone());
    let mut input_session = session_record("input-session", "2026-08-15T00:00:01Z");
    input_session.execution_binding = Some(input_binding.clone());
    insert_session(&conn, &launch_session)?;
    insert_session(&conn, &input_session)?;

    let launch_request = request_adoption_fixture("exact-launch", &launch_binding.request_digest);
    let input_request = request_adoption_fixture("exact-input", &digest_fixture('d'));
    assert!(matches!(
        resolve_launch_adoption(&conn, &launch_request, &launch_binding)?,
        AdoptionResolution::Absent
    ));
    assert!(matches!(
        resolve_input_adoption(&conn, "input-session", &input_request, &input_binding)?,
        AdoptionResolution::Absent
    ));
    insert_launch_adoption(
        &conn,
        "launch-adoption",
        "launch-session",
        &launch_request,
        &launch_binding,
        "2026-08-15T00:01:00Z",
    )?;
    insert_input_adoption(
        &conn,
        "input-adoption",
        "input-session",
        &input_request,
        &input_binding,
        "2026-08-15T00:02:00Z",
    )?;

    assert_adoption_replay(
        resolve_launch_adoption(&conn, &launch_request, &launch_binding)?,
        "launch-adoption",
        &launch_session,
    );
    assert_adoption_replay(
        resolve_input_adoption(&conn, "input-session", &input_request, &input_binding)?,
        "input-adoption",
        &input_session,
    );
    let launch_record =
        load_request_adoption_by_id(&conn, "launch-adoption")?.expect("launch record");
    assert_eq!(launch_record.operation, RequestAdoptionOperation::Launch);
    assert_eq!(launch_record.adoption_key.as_deref(), Some("exact-launch"));
    let input_record = load_request_adoption_by_id(&conn, "input-adoption")?.expect("input record");
    assert_eq!(input_record.operation, RequestAdoptionOperation::Input);
    assert_eq!(input_record.adoption_key.as_deref(), Some("exact-input"));
    Ok(())
}

// O3 forbids leaking ledger session ids (or any other retained identity)
// into errors and diagnostics. If a stored session row is malformed
// (here: unparsable `labels`), `get_session`'s failure formats the
// session id straight into its message. Exact replay must redact that
// failure at the shared `replay_resolution` boundary rather than
// propagate it, for both launch and input adoption resolution.
#[test]
fn request_adoptions_replay_redacts_malformed_session_readback_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("replay-redaction.sqlite3"))?;
    let launch_binding = execution_binding_fixture();
    let input_binding = execution_binding_with_attempt("input-session-attempt");
    let mut launch_session = session_record("launch-session", "2026-08-15T00:00:00Z");
    launch_session.execution_binding = Some(launch_binding.clone());
    let mut input_session = session_record("input-session", "2026-08-15T00:00:01Z");
    input_session.execution_binding = Some(input_binding.clone());
    insert_session(&conn, &launch_session)?;
    insert_session(&conn, &input_session)?;

    let launch_request = request_adoption_fixture("exact-launch", &launch_binding.request_digest);
    let input_request = request_adoption_fixture("exact-input", &digest_fixture('d'));
    insert_launch_adoption(
        &conn,
        "launch-adoption",
        "launch-session",
        &launch_request,
        &launch_binding,
        "2026-08-15T00:01:00Z",
    )?;
    insert_input_adoption(
        &conn,
        "input-adoption",
        "input-session",
        &input_request,
        &input_binding,
        "2026-08-15T00:02:00Z",
    )?;

    // Corrupt retained session data directly, bypassing the store API,
    // the way a reviewer-tampered or otherwise malformed row would.
    conn.execute(
        "UPDATE sessions SET labels = '{not valid json' WHERE id = ?1",
        params!["launch-session"],
    )?;
    conn.execute(
        "UPDATE sessions SET labels = '{not valid json' WHERE id = ?1",
        params!["input-session"],
    )?;

    let launch_error = resolve_launch_adoption(&conn, &launch_request, &launch_binding)
        .expect_err("malformed session data must surface as an internal failure");
    let input_error =
        resolve_input_adoption(&conn, "input-session", &input_request, &input_binding)
            .expect_err("malformed session data must surface as an internal failure");

    let sensitive = [
        "launch-session",
        "input-session",
        "launch-adoption",
        "input-adoption",
        "exact-launch",
        "exact-input",
        launch_binding.request_digest.as_str(),
        input_binding.request_digest.as_str(),
        launch_binding.attempt_id.as_str(),
        input_binding.attempt_id.as_str(),
    ];
    for error in [&launch_error, &input_error] {
        let rendered = format!("{error:#}");
        let debug_rendered = format!("{error:?}");
        for value in sensitive {
            assert!(
                !rendered.contains(value),
                "error display must not leak {value}: {rendered}"
            );
            assert!(
                !debug_rendered.contains(value),
                "error debug chain must not leak {value}: {debug_rendered}"
            );
        }
    }
    Ok(())
}

#[test]
fn request_adoptions_each_same_key_identity_difference_conflicts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("identity-conflicts.sqlite3"))?;
    let mut binding = execution_binding_fixture();
    binding.parent = Some(crate::execution_binding::ExecutionBindingParent {
        session_id: "parent-session".to_string(),
        graph_id: "parent-graph".to_string(),
        node_id: "parent-node".to_string(),
        attempt_id: "parent-attempt".to_string(),
    });
    binding.delegation_digest = Some(digest_fixture('d'));
    let mut session = session_record("identity-session", "2026-08-15T00:00:00Z");
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;
    let request = request_adoption_fixture("identity-key", &binding.request_digest);
    insert_launch_adoption(
        &conn,
        "identity-adoption",
        "identity-session",
        &request,
        &binding,
        "2026-08-15T00:00:00Z",
    )?;

    // O3 contract §6: every hidden identity member (contract, operation,
    // digest, input session, binding) must collapse to the same
    // `requestAdoption.key` conflict when the submitted key matches an
    // existing row that is not an exact replay - the specific field that
    // differs must never leak.
    let mut changed_contract = request.clone();
    changed_contract.contract = "psyche.request_adoption.v2".to_string();
    assert_adoption_conflict(
        resolve_launch_adoption(&conn, &changed_contract, &binding)?,
        "requestAdoption.key",
    );
    let mut changed_digest = request.clone();
    changed_digest.request_digest = digest_fixture('e');
    assert_adoption_conflict(
        resolve_launch_adoption(&conn, &changed_digest, &binding)?,
        "requestAdoption.key",
    );
    assert_adoption_conflict(
        resolve_input_adoption(&conn, "identity-session", &request, &binding)?,
        "requestAdoption.key",
    );

    let mut other_session = session_record("identity-session-2", "2026-08-15T00:00:00Z");
    other_session.execution_binding = Some(binding.clone());
    insert_session(&conn, &other_session)?;
    let input_request = request_adoption_fixture("identity-input-key", &binding.request_digest);
    insert_input_adoption(
        &conn,
        "identity-input-adoption",
        "identity-session",
        &input_request,
        &binding,
        "2026-08-15T00:00:01Z",
    )?;
    assert_adoption_conflict(
        resolve_input_adoption(&conn, "identity-session-2", &input_request, &binding)?,
        "requestAdoption.key",
    );

    type BindingMutation = Box<dyn Fn(&mut crate::execution_binding::ExecutionBinding)>;
    let binding_cases: Vec<(&'static str, BindingMutation)> = vec![
        (
            "executionBinding.contract",
            Box::new(|value| value.contract = "psyche.execution_binding.v2".to_string()),
        ),
        (
            "executionBinding.principalRef",
            Box::new(|value| value.principal_ref = "principal:other".to_string()),
        ),
        (
            "executionBinding.familiarId",
            Box::new(|value| value.familiar_id = "other-familiar".to_string()),
        ),
        (
            "executionBinding.familiarSnapshotDigest",
            Box::new(|value| value.familiar_snapshot_digest = digest_fixture('e')),
        ),
        (
            "executionBinding.projectDigest",
            Box::new(|value| value.project_digest = digest_fixture('e')),
        ),
        (
            "executionBinding.graphId",
            Box::new(|value| value.graph_id = "other-graph".to_string()),
        ),
        (
            "executionBinding.nodeId",
            Box::new(|value| value.node_id = "other-node".to_string()),
        ),
        (
            "executionBinding.attemptId",
            Box::new(|value| value.attempt_id = "other-attempt".to_string()),
        ),
        (
            "executionBinding.requestDigest",
            Box::new(|value| value.request_digest = digest_fixture('e')),
        ),
        (
            "executionBinding.policyRevision",
            Box::new(|value| value.policy_revision = "policy:other".to_string()),
        ),
        (
            "executionBinding.expiresAt",
            Box::new(|value| value.expires_at = "2098-01-01T00:00:00Z".to_string()),
        ),
        (
            "parent.sessionId",
            Box::new(|value| {
                value.parent.as_mut().expect("parent").session_id = "other-parent".to_string();
            }),
        ),
        (
            "parent.graphId",
            Box::new(|value| {
                value.parent.as_mut().expect("parent").graph_id = "other-parent-graph".to_string();
            }),
        ),
        (
            "parent.nodeId",
            Box::new(|value| {
                value.parent.as_mut().expect("parent").node_id = "other-parent-node".to_string();
            }),
        ),
        (
            "parent.attemptId",
            Box::new(|value| {
                value.parent.as_mut().expect("parent").attempt_id =
                    "other-parent-attempt".to_string();
            }),
        ),
        ("parent", Box::new(|value| value.parent = None)),
        (
            "executionBinding.delegationDigest",
            Box::new(|value| value.delegation_digest = Some(digest_fixture('e'))),
        ),
    ];
    for (mutated_field, mutate) in binding_cases {
        let mut changed = binding.clone();
        mutate(&mut changed);
        let resolution = resolve_launch_adoption(&conn, &request, &changed)?;
        match resolution {
            AdoptionResolution::Conflict { field } => assert_eq!(
                field, "requestAdoption.key",
                "binding mismatch at {mutated_field} must not leak its field path"
            ),
            other => panic!(
                "expected conflict at requestAdoption.key for {mutated_field}, got {other:?}"
            ),
        }
    }
    Ok(())
}

#[test]
fn request_adoptions_global_key_and_attempt_scope_conflicts() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("global-conflicts.sqlite3"))?;
    let binding = execution_binding_fixture();
    let second_binding = execution_binding_with_attempt("second-attempt");
    for (id, value) in [
        ("global-session-1", &binding),
        ("global-session-2", &second_binding),
    ] {
        let mut session = session_record(id, "2026-08-15T00:00:00Z");
        session.execution_binding = Some(value.clone());
        insert_session(&conn, &session)?;
    }
    let launch_request = request_adoption_fixture("global-key", &binding.request_digest);
    insert_launch_adoption(
        &conn,
        "global-launch",
        "global-session-1",
        &launch_request,
        &binding,
        "2026-08-15T00:00:00Z",
    )?;

    assert_adoption_conflict(
        resolve_input_adoption(
            &conn,
            "global-session-2",
            &request_adoption_fixture("global-key", &digest_fixture('d')),
            &second_binding,
        )?,
        "requestAdoption.key",
    );
    assert_adoption_conflict(
        resolve_launch_adoption(
            &conn,
            &request_adoption_fixture("different-key", &binding.request_digest),
            &binding,
        )?,
        "executionBinding.attemptId",
    );

    let input_request = request_adoption_fixture("input-global-key", &digest_fixture('e'));
    insert_input_adoption(
        &conn,
        "global-input",
        "global-session-2",
        &input_request,
        &second_binding,
        "2026-08-15T00:00:00Z",
    )?;
    assert_adoption_conflict(
        resolve_input_adoption(&conn, "global-session-1", &input_request, &binding)?,
        "requestAdoption.key",
    );
    assert_adoption_conflict(
        resolve_launch_adoption(&conn, &input_request, &second_binding)?,
        "requestAdoption.key",
    );
    Ok(())
}

#[test]
fn request_adoptions_different_attempt_id_succeeds() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("different-attempt.sqlite3"))?;
    let first = execution_binding_fixture();
    let second = execution_binding_with_attempt("attempt-2");
    for (id, binding) in [
        ("attempt-session-1", &first),
        ("attempt-session-2", &second),
    ] {
        let mut session = session_record(id, "2026-08-15T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
    }
    insert_launch_adoption(
        &conn,
        "attempt-adoption-1",
        "attempt-session-1",
        &request_adoption_fixture("attempt-key-1", &first.request_digest),
        &first,
        "2026-08-15T00:00:00Z",
    )?;
    let second_request = request_adoption_fixture("attempt-key-2", &second.request_digest);
    assert!(matches!(
        resolve_launch_adoption(&conn, &second_request, &second)?,
        AdoptionResolution::Absent
    ));
    insert_launch_adoption(
        &conn,
        "attempt-adoption-2",
        "attempt-session-2",
        &second_request,
        &second,
        "2026-08-15T00:00:00Z",
    )?;
    assert_eq!(raw_adoption_rows(&conn)?.len(), 2);
    Ok(())
}

#[test]
fn request_adoption_insert_helpers_reject_incomplete_identity() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("insert-validation.sqlite3"))?;
    let binding = execution_binding_fixture();
    let other_binding = execution_binding_with_attempt("other-attempt");
    let mut session = session_record("validated-session", "2026-08-15T00:00:00Z");
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;

    let mut invalid_request =
        request_adoption_fixture("invalid key with spaces", &binding.request_digest);
    assert!(insert_launch_adoption(
        &conn,
        "invalid-key",
        "validated-session",
        &invalid_request,
        &binding,
        "2026-08-15T00:00:00Z",
    )
    .is_err());
    invalid_request = request_adoption_fixture("valid-key", &digest_fixture('d'));
    assert!(insert_launch_adoption(
        &conn,
        "mismatched-digest",
        "validated-session",
        &invalid_request,
        &binding,
        "2026-08-15T00:00:00Z",
    )
    .is_err());
    assert!(insert_input_adoption(
        &conn,
        "mismatched-session-binding",
        "validated-session",
        &request_adoption_fixture("input-key", &digest_fixture('d')),
        &other_binding,
        "2026-08-15T00:00:00Z",
    )
    .is_err());
    let mut invalid_binding = binding.clone();
    invalid_binding.project_digest = "not-a-digest".to_string();
    assert!(insert_input_adoption(
        &conn,
        "invalid-binding",
        "validated-session",
        &request_adoption_fixture("input-key-2", &digest_fixture('d')),
        &invalid_binding,
        "2026-08-15T00:00:00Z",
    )
    .is_err());
    assert!(insert_input_adoption(
        &conn,
        "missing-session",
        "missing-session",
        &request_adoption_fixture("input-key-3", &digest_fixture('d')),
        &binding,
        "2026-08-15T00:00:00Z",
    )
    .is_err());
    assert!(raw_adoption_rows(&conn)?.is_empty());
    Ok(())
}

#[test]
fn request_adoptions_separate_connection_insert_races_have_one_winner() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("races.sqlite3");
    let conn = open_store(&path)?;
    let launch_binding = execution_binding_fixture();
    let input_binding = execution_binding_with_attempt("input-attempt");
    let cross_launch_binding = execution_binding_with_attempt("cross-launch-attempt");
    let cross_input_binding = execution_binding_with_attempt("cross-input-attempt");
    for (id, binding) in [
        ("race-launch-session", &launch_binding),
        ("race-input-session", &input_binding),
        ("race-cross-launch-session", &cross_launch_binding),
        ("race-cross-input-session", &cross_input_binding),
    ] {
        let mut session = session_record(id, "2026-08-15T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
    }
    drop(conn);

    let launch_barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut launch_handles = Vec::new();
    for suffix in ["a", "b"] {
        let path = path.clone();
        let barrier = std::sync::Arc::clone(&launch_barrier);
        let binding = launch_binding.clone();
        launch_handles.push(std::thread::spawn(move || {
            let conn = open_initialized_store(&path)?;
            let request = request_adoption_fixture("race-launch-key", &binding.request_digest);
            barrier.wait();
            insert_launch_adoption(
                &conn,
                &format!("race-launch-{suffix}"),
                "race-launch-session",
                &request,
                &binding,
                "2026-08-15T00:00:00Z",
            )
        }));
    }
    launch_barrier.wait();
    let launch_results = launch_handles
        .into_iter()
        .map(|handle| handle.join().expect("launch race thread"))
        .collect::<Vec<_>>();
    assert_eq!(
        launch_results
            .iter()
            .filter(|result| result.is_ok())
            .count(),
        1,
        "{launch_results:?}"
    );

    let input_barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let mut input_handles = Vec::new();
    for suffix in ["a", "b"] {
        let path = path.clone();
        let barrier = std::sync::Arc::clone(&input_barrier);
        let binding = input_binding.clone();
        input_handles.push(std::thread::spawn(move || {
            let conn = open_initialized_store(&path)?;
            let request = request_adoption_fixture("race-input-key", &digest_fixture('d'));
            barrier.wait();
            insert_input_adoption(
                &conn,
                &format!("race-input-{suffix}"),
                "race-input-session",
                &request,
                &binding,
                "2026-08-15T00:00:00Z",
            )
        }));
    }
    input_barrier.wait();
    let input_results = input_handles
        .into_iter()
        .map(|handle| handle.join().expect("input race thread"))
        .collect::<Vec<_>>();
    assert_eq!(
        input_results.iter().filter(|result| result.is_ok()).count(),
        1,
        "{input_results:?}"
    );

    let cross_barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let launch_path = path.clone();
    let launch_barrier = std::sync::Arc::clone(&cross_barrier);
    let launch_binding_for_thread = cross_launch_binding.clone();
    let cross_launch = std::thread::spawn(move || {
        let conn = open_initialized_store(&launch_path)?;
        let request =
            request_adoption_fixture("race-cross-key", &launch_binding_for_thread.request_digest);
        launch_barrier.wait();
        insert_launch_adoption(
            &conn,
            "race-cross-launch",
            "race-cross-launch-session",
            &request,
            &launch_binding_for_thread,
            "2026-08-15T00:00:00Z",
        )
    });
    let input_path = path.clone();
    let input_barrier = std::sync::Arc::clone(&cross_barrier);
    let input_binding_for_thread = cross_input_binding.clone();
    let cross_input = std::thread::spawn(move || {
        let conn = open_initialized_store(&input_path)?;
        let request = request_adoption_fixture("race-cross-key", &digest_fixture('d'));
        input_barrier.wait();
        insert_input_adoption(
            &conn,
            "race-cross-input",
            "race-cross-input-session",
            &request,
            &input_binding_for_thread,
            "2026-08-15T00:00:00Z",
        )
    });
    cross_barrier.wait();
    let cross_results = [
        cross_launch.join().expect("cross-operation launch race"),
        cross_input.join().expect("cross-operation input race"),
    ];
    assert_eq!(
        cross_results.iter().filter(|result| result.is_ok()).count(),
        1,
        "{cross_results:?}"
    );

    let conn = open_initialized_store(&path)?;
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM request_adoptions
                 WHERE adoption_key IN (
                    'race-launch-key', 'race-input-key', 'race-cross-key'
                 )",
            [],
            |row| row.get::<_, i64>(0),
        )?,
        3
    );
    Ok(())
}

#[test]
fn request_adoptions_close_reopen_preserves_exact_record_and_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("reopen.sqlite3");
    let binding = execution_binding_fixture();
    let request = request_adoption_fixture("reopen-key", &binding.request_digest);
    let input_request = request_adoption_fixture("reopen-input-key", &digest_fixture('d'));
    let expected_session = {
        let conn = open_store(&path)?;
        let mut session = session_record("reopen-session", "2026-08-15T00:00:00Z");
        session.execution_binding = Some(binding.clone());
        insert_session(&conn, &session)?;
        insert_launch_adoption(
            &conn,
            "reopen-adoption",
            "reopen-session",
            &request,
            &binding,
            "2026-08-15T00:01:00Z",
        )?;
        insert_input_adoption(
            &conn,
            "reopen-input-adoption",
            "reopen-session",
            &input_request,
            &binding,
            "2026-08-15T00:02:00Z",
        )?;
        let launch_before = load_request_adoption_by_id(&conn, "reopen-adoption")?.expect("record");
        let input_before =
            load_request_adoption_by_id(&conn, "reopen-input-adoption")?.expect("record");
        assert_adoption_replay(
            resolve_launch_adoption(&conn, &request, &binding)?,
            "reopen-adoption",
            &session,
        );
        assert_adoption_replay(
            resolve_input_adoption(&conn, "reopen-session", &input_request, &binding)?,
            "reopen-input-adoption",
            &session,
        );
        (launch_before, input_before, session)
    };

    initialize_store(&path)?;
    let conn = open_initialized_store(&path)?;
    let after = load_request_adoption_by_id(&conn, "reopen-adoption")?.expect("record");
    assert_eq!(after, expected_session.0);
    let input_after = load_request_adoption_by_id(&conn, "reopen-input-adoption")?.expect("record");
    assert_eq!(input_after, expected_session.1);
    assert_adoption_replay(
        resolve_launch_adoption(&conn, &request, &binding)?,
        "reopen-adoption",
        &expected_session.2,
    );
    assert_adoption_replay(
        resolve_input_adoption(&conn, "reopen-session", &input_request, &binding)?,
        "reopen-input-adoption",
        &expected_session.2,
    );
    Ok(())
}

#[test]
fn adopted_input_atomic_not_live_rolls_back_without_rows() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let mut conn = open_store(&temp.path().join("not-live-input.sqlite3"))?;
    let binding = execution_binding_fixture();
    let mut session = session_record("not-live-input", "2026-08-15T00:00:00Z");
    session.status = "completed".to_string();
    session.execution_binding = Some(binding.clone());
    insert_session(&conn, &session)?;
    let request = request_adoption_fixture("not-live-input-key", &digest_fixture('d'));

    let result = acquire_session_input_lease_and_adopt(
        &mut conn,
        &session.id,
        &request,
        &binding,
        "2026-08-15T00:01:00Z",
    )?;

    assert_eq!(result, InputAdoptionResult::NotLive);
    assert!(conn.is_autocommit(), "helper must close its transaction");
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM request_adoptions WHERE session_id = ?1",
            [&session.id],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM session_input_leases WHERE session_id = ?1",
            [&session.id],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ?1",
            [&session.id],
            |row| row.get::<_, i64>(0),
        )?,
        0
    );
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.rollback()?;
    Ok(())
}

#[test]
fn request_adoptions_have_no_production_mutation_or_prune_helpers() {
    let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src_dir.join("store.rs")];
    for entry in std::fs::read_dir(src_dir.join("store")).expect("read src/store") {
        let path = entry.expect("store dir entry").path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    assert!(files.len() > 1, "expected store submodules to be audited");
    for file in files {
        let source = std::fs::read_to_string(&file).expect("read store source");
        for verb in ["update", "delete", "prune"] {
            let forbidden = ["pub fn ", verb, "_request_", "adoption"].concat();
            assert!(
                !source.contains(&forbidden),
                "append-only ledger exposed forbidden helper {forbidden} in {}",
                file.display()
            );
        }
    }
}

#[test]
fn execution_binding_fresh_schema_has_column() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let cols = table_columns(&conn, "sessions")?;
    assert!(
        cols.iter().any(|c| c == "execution_binding_json"),
        "sessions.execution_binding_json column missing; cols={cols:?}"
    );
    Ok(())
}

#[test]
fn execution_binding_legacy_migration_defaults_null() -> Result<()> {
    // Simulate a pre-feature store that predates the execution_binding_json
    // column (same shape used by legacy_db_without_familiar_id_column_migrates_in_place).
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
    assert!(cols.iter().any(|c| c == "execution_binding_json"));
    let raw: Option<String> = conn.query_row(
        "SELECT execution_binding_json FROM sessions WHERE id='legacy-1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(raw, None);
    let migrated = get_session(&conn, "legacy-1")?.expect("legacy row should still read back");
    assert_eq!(migrated.execution_binding, None);
    Ok(())
}

#[test]
fn execution_binding_round_trips_through_insert_get_list_and_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let mut bound = session_record("bound", "2026-06-03T00:00:00Z");
    bound.execution_binding = Some(execution_binding_fixture());
    let unbound = session_record("unbound", "2026-06-03T00:00:01Z");
    {
        let conn = open_store(&path)?;
        insert_session(&conn, &bound)?;
        insert_session(&conn, &unbound)?;

        let got_bound = get_session(&conn, "bound")?.expect("bound session exists");
        assert_eq!(
            got_bound.execution_binding,
            Some(execution_binding_fixture())
        );
        let got_unbound = get_session(&conn, "unbound")?.expect("unbound session exists");
        assert_eq!(got_unbound.execution_binding, None);

        let listed = list_sessions(&conn)?;
        let listed_bound = listed.iter().find(|s| s.id == "bound").unwrap();
        let listed_unbound = listed.iter().find(|s| s.id == "unbound").unwrap();
        assert_eq!(
            listed_bound.execution_binding,
            Some(execution_binding_fixture())
        );
        assert_eq!(listed_unbound.execution_binding, None);
    }
    // Reopen the store from disk — the typed value must round-trip
    // through a fresh connection, not just survive in-process.
    {
        let conn = open_store(&path)?;
        let reopened = get_session(&conn, "bound")?.expect("bound session exists after reopen");
        assert_eq!(
            reopened.execution_binding,
            Some(execution_binding_fixture())
        );
    }
    Ok(())
}

#[test]
fn execution_binding_raw_json_is_byte_identical_across_reopen() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("test.sqlite3");
    let mut bound = session_record("bound", "2026-06-03T00:00:00Z");
    bound.execution_binding = Some(execution_binding_fixture());
    let before = {
        let conn = open_store(&path)?;
        insert_session(&conn, &bound)?;
        conn.query_row(
            "SELECT execution_binding_json FROM sessions WHERE id='bound'",
            [],
            |row| row.get::<_, String>(0),
        )?
    };
    let after = {
        let conn = open_store(&path)?;
        conn.query_row(
            "SELECT execution_binding_json FROM sessions WHERE id='bound'",
            [],
            |row| row.get::<_, String>(0),
        )?
    };
    assert_eq!(
        before, after,
        "raw stored JSON must be byte-identical across reopen"
    );
    assert_eq!(
        before,
        serde_json::to_string(&execution_binding_fixture()).unwrap()
    );
    Ok(())
}

#[test]
fn execution_binding_invalid_json_stored_text_is_a_store_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("s1", "2026-06-03T00:00:00Z"))?;
    conn.execute(
        "UPDATE sessions SET execution_binding_json = ?1 WHERE id = 's1'",
        params!["{not valid json"],
    )?;
    let error = get_session(&conn, "s1").expect_err("invalid JSON must be a store error");
    assert!(
        error.to_string().to_lowercase().contains("session"),
        "unexpected error: {error:#}"
    );
    Ok(())
}

#[test]
fn execution_binding_unsupported_contract_stored_text_is_a_store_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("s1", "2026-06-03T00:00:00Z"))?;
    let mut binding = execution_binding_fixture();
    binding.contract = "psyche.execution_binding.v0".to_string();
    let raw = serde_json::to_string(&binding).unwrap();
    conn.execute(
        "UPDATE sessions SET execution_binding_json = ?1 WHERE id = 's1'",
        params![raw],
    )?;
    let result = get_session(&conn, "s1");
    assert!(
        result.is_err(),
        "unsupported contract stored text must be a store error, got: {result:?}"
    );
    Ok(())
}

#[test]
fn execution_binding_invalid_digest_stored_text_is_a_store_error() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("s1", "2026-06-03T00:00:00Z"))?;
    let mut binding = execution_binding_fixture();
    binding.project_digest = "not-a-digest".to_string();
    let raw = serde_json::to_string(&binding).unwrap();
    conn.execute(
        "UPDATE sessions SET execution_binding_json = ?1 WHERE id = 's1'",
        params![raw],
    )?;
    let result = get_session(&conn, "s1");
    assert!(
        result.is_err(),
        "invalid digest shape stored text must be a store error, got: {result:?}"
    );
    Ok(())
}

#[test]
fn execution_binding_invalid_shape_stored_text_is_a_store_error() -> Result<()> {
    // A syntactically valid JSON object that is missing required
    // executionBinding members must still be rejected, never silently
    // treated as None.
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    insert_session(&conn, &session_record("s1", "2026-06-03T00:00:00Z"))?;
    conn.execute(
        "UPDATE sessions SET execution_binding_json = ?1 WHERE id = 's1'",
        params![serde_json::json!({ "contract": crate::execution_binding::CONTRACT }).to_string()],
    )?;
    let result = get_session(&conn, "s1");
    assert!(
        result.is_err(),
        "shape violation stored text must be a store error, got: {result:?}"
    );
    Ok(())
}

#[test]
fn execution_binding_unbound_session_serializes_execution_binding_null() -> Result<()> {
    let record = session_record("s1", "2026-06-03T00:00:00Z");
    let value = serde_json::to_value(&record).unwrap();
    assert_eq!(value["execution_binding"], serde_json::Value::Null);
    Ok(())
}

#[test]
fn execution_binding_bound_session_serializes_full_typed_object() -> Result<()> {
    let mut record = session_record("s1", "2026-06-03T00:00:00Z");
    record.execution_binding = Some(execution_binding_fixture());
    let value = serde_json::to_value(&record).unwrap();
    let binding = &value["execution_binding"];
    assert_eq!(binding["contract"], crate::execution_binding::CONTRACT);
    assert_eq!(binding["familiarId"], "sage");
    assert_eq!(binding["projectDigest"], digest_fixture('b'));
    assert_eq!(binding["parent"], serde_json::Value::Null);
    Ok(())
}

#[test]
fn execution_binding_two_sessions_with_identical_bindings_both_insert() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let mut first = session_record("s1", "2026-06-03T00:00:00Z");
    first.execution_binding = Some(execution_binding_fixture());
    let mut second = session_record("s2", "2026-06-03T00:00:01Z");
    second.execution_binding = Some(execution_binding_fixture());
    insert_session(&conn, &first)?;
    insert_session(&conn, &second)?;

    let got_first = get_session(&conn, "s1")?.expect("first session exists");
    let got_second = get_session(&conn, "s2")?.expect("second session exists");
    assert_eq!(
        got_first.execution_binding,
        Some(execution_binding_fixture())
    );
    assert_eq!(
        got_second.execution_binding,
        Some(execution_binding_fixture())
    );
    Ok(())
}

#[test]
fn execution_binding_survives_status_and_archive_updates_unchanged() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let mut bound = session_record("s1", "2026-06-03T00:00:00Z");
    bound.execution_binding = Some(execution_binding_fixture());
    insert_session(&conn, &bound)?;
    let raw_before: String = conn.query_row(
        "SELECT execution_binding_json FROM sessions WHERE id='s1'",
        [],
        |row| row.get(0),
    )?;

    update_session_status(&conn, "s1", "completed", Some(0), "2026-06-03T00:01:00Z")?;
    archive_session(&conn, "s1", "2026-06-03T00:02:00Z")?;
    summon_session(&conn, "s1", "2026-06-03T00:03:00Z")?;

    let raw_after: String = conn.query_row(
        "SELECT execution_binding_json FROM sessions WHERE id='s1'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        raw_before, raw_after,
        "normal status/archive updates must not touch the binding bytes"
    );
    let reread = get_session(&conn, "s1")?.expect("session still exists");
    assert_eq!(reread.execution_binding, Some(execution_binding_fixture()));
    Ok(())
}

#[test]
fn execution_binding_insert_if_absent_persists_binding() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("test.sqlite3"))?;
    let mut bound = session_record("s1", "2026-06-03T00:00:00Z");
    bound.execution_binding = Some(execution_binding_fixture());

    let inserted = insert_session_if_absent(&conn, &bound)?;
    assert!(
        inserted,
        "first insert_session_if_absent call should insert"
    );
    let got = get_session(&conn, "s1")?.expect("session exists");
    assert_eq!(got.execution_binding, Some(execution_binding_fixture()));

    // A second call with a different binding must be ignored (row already
    // exists), proving the original stored bytes are untouched.
    let mut other = bound.clone();
    other.execution_binding = None;
    let inserted_again = insert_session_if_absent(&conn, &other)?;
    assert!(
        !inserted_again,
        "row already exists; insert must be ignored"
    );
    let still_bound = get_session(&conn, "s1")?.expect("session exists");
    assert_eq!(
        still_bound.execution_binding,
        Some(execution_binding_fixture())
    );
    Ok(())
}

// -------------------------------------------------------------------------
// ingest_external_transcript tests
// -------------------------------------------------------------------------

fn write_transcript(path: &std::path::Path, lines: &[&str]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = std::fs::File::create(path)?;
    for line in lines {
        writeln!(f, "{line}")?;
    }
    Ok(())
}

#[test]
fn ingest_external_transcript_indexes_text_and_makes_it_searchable() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let db_path = temp.path().join("coven.db");
    let conn = open_store(&db_path)?;

    // Write a small fixture transcript (coven-code TranscriptEntry shape).
    let transcript_path = temp.path().join("ext-sess.jsonl");
    write_transcript(
        &transcript_path,
        &[
            r#"{"type":"user","message":{"content":[{"type":"text","text":"SEARCHABLE_TOKEN the quick brown fox"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Hello, I can help with that."}]}}"#,
            r#"{"type":"unknown_type"}"#, // no extractable text — should be skipped
        ],
    )?;

    // Insert the external session pointing at the transcript.
    let mut sess = session_record("ext-ingest-1", "2026-07-01T10:00:00Z");
    sess.external = true;
    sess.transcript_path = Some(transcript_path.to_string_lossy().to_string());
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T10:00:01Z";
    let n = ingest_external_transcript(&conn, "ext-ingest-1", temp.path(), now)?;
    assert_eq!(n, 2, "two text chunks should be indexed");

    // FTS search must find the token.
    let hits = search_events(&conn, "SEARCHABLE_TOKEN")?;
    assert_eq!(hits.len(), 1, "search should return one hit");
    assert_eq!(hits[0].session_id, "ext-ingest-1");
    assert_eq!(hits[0].kind, "transcript_text");

    Ok(())
}

#[test]
fn ingest_external_transcript_is_idempotent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    let transcript_path = temp.path().join("idem.jsonl");
    write_transcript(
        &transcript_path,
        &[r#"{"type":"user","message":{"content":[{"type":"text","text":"idempotency check"}]}}"#],
    )?;

    let mut sess = session_record("ext-idem", "2026-07-01T11:00:00Z");
    sess.external = true;
    sess.transcript_path = Some(transcript_path.to_string_lossy().to_string());
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T11:00:01Z";
    let first = ingest_external_transcript(&conn, "ext-idem", temp.path(), now)?;
    assert_eq!(first, 1, "first call should index one chunk");

    // Second call must be a no-op: transcript_indexed_at is already set.
    let second = ingest_external_transcript(&conn, "ext-idem", temp.path(), now)?;
    assert_eq!(second, 0, "second call should be a no-op");

    // Exactly one event should exist — no duplicates.
    let events = list_events(&conn, "ext-idem")?;
    assert_eq!(events.len(), 1, "no duplicate events on re-ingest");

    Ok(())
}

#[test]
fn ingest_external_transcript_skips_non_external_session() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    // A normal (non-external) session.
    let sess = session_record("internal-sess", "2026-07-01T12:00:00Z");
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T12:00:01Z";
    let n = ingest_external_transcript(&conn, "internal-sess", temp.path(), now)?;
    assert_eq!(n, 0, "non-external session should be skipped");

    let events = list_events(&conn, "internal-sess")?;
    assert!(events.is_empty(), "no events should be inserted");

    Ok(())
}

#[test]
fn ingest_external_transcript_skips_when_no_transcript_path() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    let mut sess = session_record("ext-no-path", "2026-07-01T13:00:00Z");
    sess.external = true;
    // transcript_path is intentionally None.
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T13:00:01Z";
    let n = ingest_external_transcript(&conn, "ext-no-path", temp.path(), now)?;
    assert_eq!(n, 0, "session without transcript_path should be skipped");

    Ok(())
}

#[test]
fn ingest_external_transcript_returns_zero_for_missing_file() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    let mut sess = session_record("ext-missing", "2026-07-01T14:00:00Z");
    sess.external = true;
    sess.transcript_path = Some("/tmp/nonexistent-coven-transcript.jsonl".to_string());
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T14:00:01Z";
    let n = ingest_external_transcript(&conn, "ext-missing", temp.path(), now)?;
    assert_eq!(n, 0, "missing file should return 0 without error");

    // transcript_indexed_at must remain NULL so a future retry is possible.
    let indexed_at: Option<String> = conn
        .query_row(
            "SELECT transcript_indexed_at FROM sessions WHERE id = 'ext-missing'",
            [],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    assert!(
        indexed_at.is_none(),
        "transcript_indexed_at should stay NULL so the session retries later"
    );

    Ok(())
}

#[test]
fn ingest_external_transcript_fallback_top_level_text() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = open_store(&temp.path().join("coven.db"))?;

    let transcript_path = temp.path().join("toplevel.jsonl");
    write_transcript(&transcript_path, &[r#"{"text":"TOPLEVEL_FALLBACK_TOKEN"}"#])?;

    let mut sess = session_record("ext-fallback", "2026-07-01T15:00:00Z");
    sess.external = true;
    sess.transcript_path = Some(transcript_path.to_string_lossy().to_string());
    insert_session(&conn, &sess)?;

    let now = "2026-07-01T15:00:01Z";
    let n = ingest_external_transcript(&conn, "ext-fallback", temp.path(), now)?;
    assert_eq!(n, 1, "fallback text extraction should yield one chunk");

    let hits = search_events(&conn, "TOPLEVEL_FALLBACK_TOKEN")?;
    assert_eq!(hits.len(), 1, "top-level text should be searchable");

    Ok(())
}
