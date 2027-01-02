//! SQLite persistence for routine definitions (coven#816).
//!
//! Definitions live in the single Coven store as `definition_json` rows. The
//! scheduler and run ledger join on `id`; the definition row is the identity
//! anchor, so updates mutate in place while the id stays stable.

use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

use super::definition::{RoutineDefinition, RoutineTimezone};

pub const AUTOMATION_DEFINITIONS_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS automation_definitions (
        id TEXT PRIMARY KEY NOT NULL,
        name TEXT NOT NULL,
        status TEXT NOT NULL,
        definition_json TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1),
        definition_digest TEXT,
        lifecycle_state TEXT NOT NULL DEFAULT 'draft'
            CHECK (lifecycle_state IN ('draft', 'paused', 'active', 'disabled', 'invalid')),
        tombstoned_at TEXT,
        authority_version INTEGER NOT NULL DEFAULT 0 CHECK (authority_version IN (0, 1)),
        rich_definition_json TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );

    CREATE INDEX IF NOT EXISTS idx_automation_definitions_updated_at
        ON automation_definitions(updated_at DESC);

    -- What each revision of a richly authored definition meant, retained
    -- after later revisions replace the current rich body.
    CREATE TABLE IF NOT EXISTS automation_rich_definition_revisions (
        automation_id TEXT NOT NULL,
        revision INTEGER NOT NULL CHECK (revision >= 1),
        rich_definition_json TEXT NOT NULL,
        integrity TEXT NOT NULL,
        recorded_at TEXT NOT NULL,
        PRIMARY KEY (automation_id, revision)
    );

    -- A mission's internal definition (see `missions`). The row marks the
    -- definition as not a routine, and records the one-run owner grant.
    -- `scopes_json` is added by `ensure_mission_columns`, never here, so a
    -- fresh store and one created before the column share one table form.
    CREATE TABLE IF NOT EXISTS automation_missions (
        mission_id TEXT PRIMARY KEY NOT NULL,
        automation_id TEXT NOT NULL UNIQUE,
        occurrence_id TEXT NOT NULL UNIQUE,
        adoption_key TEXT NOT NULL UNIQUE,
        request_digest TEXT NOT NULL CHECK (length(request_digest) = 64),
        authority TEXT NOT NULL CHECK (authority = 'owner_local'),
        principal_id TEXT NOT NULL,
        familiar_root_id TEXT NOT NULL,
        familiar_revision_id TEXT NOT NULL,
        envelope_id TEXT NOT NULL,
        envelope_descriptor_digest TEXT NOT NULL CHECK (length(envelope_descriptor_digest) = 64),
        project_cwd TEXT NOT NULL,
        statement TEXT NOT NULL,
        timeout_minutes INTEGER NOT NULL CHECK (timeout_minutes BETWEEN 1 AND 60),
        submitted_at TEXT NOT NULL,
        valid_until TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_automation_missions_scope
        ON automation_missions (familiar_root_id, project_cwd);
    CREATE TRIGGER IF NOT EXISTS automation_missions_immutable
    BEFORE UPDATE ON automation_missions
    BEGIN
        SELECT RAISE(ABORT, 'automation missions are immutable');
    END;
    CREATE TRIGGER IF NOT EXISTS automation_missions_retained
    BEFORE DELETE ON automation_missions
    BEGIN
        SELECT RAISE(ABORT, 'automation missions are never deleted');
    END;
";

pub const AUTOMATION_TIMEZONE_MIGRATIONS_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS automation_timezone_migrations (
        automation_id TEXT NOT NULL,
        from_revision INTEGER NOT NULL,
        to_revision INTEGER NOT NULL,
        from_timezone TEXT NOT NULL,
        to_timezone TEXT NOT NULL,
        previous_definition_json TEXT NOT NULL,
        previous_definition_digest TEXT,
        definition_digest TEXT NOT NULL,
        migrated_at TEXT NOT NULL,
        PRIMARY KEY (automation_id, from_revision)
    );
";

pub struct RoutineRecord {
    pub id: String,
    pub name: String,
    pub status: String,
    pub definition_json: String,
    pub revision: u64,
    pub definition_digest: Option<String>,
    pub lifecycle_state: String,
    pub tombstoned_at: Option<String>,
    pub updated_at: String,
}

pub(super) fn revision_from_row(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let revision = row.get::<_, i64>(index)?;
    u64::try_from(revision).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}

pub(crate) fn ensure_definition_command_columns(conn: &Connection) -> Result<()> {
    let columns = conn
        .prepare("PRAGMA table_info(automation_definitions)")
        .context("failed to inspect automation_definitions schema")?
        .query_map([], |row| row.get::<_, String>(1))
        .context("failed to enumerate automation_definitions columns")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read automation_definitions columns")?;
    if !columns.iter().any(|column| column == "revision") {
        conn.execute(
            "ALTER TABLE automation_definitions
             ADD COLUMN revision INTEGER NOT NULL DEFAULT 1 CHECK (revision >= 1)",
            [],
        )
        .context("failed to add automation definition revision column")?;
    }
    if !columns.iter().any(|column| column == "tombstoned_at") {
        conn.execute(
            "ALTER TABLE automation_definitions ADD COLUMN tombstoned_at TEXT",
            [],
        )
        .context("failed to add automation definition tombstone column")?;
    }
    if !columns.iter().any(|column| column == "authority_version") {
        conn.execute(
            "ALTER TABLE automation_definitions
             ADD COLUMN authority_version INTEGER NOT NULL DEFAULT 0
             CHECK (authority_version IN (0, 1))",
            [],
        )
        .context("failed to add automation definition authority version column")?;
    }
    if !columns
        .iter()
        .any(|column| column == "rich_definition_json")
    {
        conn.execute(
            "ALTER TABLE automation_definitions ADD COLUMN rich_definition_json TEXT",
            [],
        )
        .context("failed to add automation definition rich body column")?;
    }
    Ok(())
}

/// Adds the columns `automation_missions` gained after the table was created.
/// Each is nullable: adding one rewrites no recorded mission, and a mission
/// recorded before the column reads as one without the field.
pub(crate) fn ensure_mission_columns(conn: &Connection) -> Result<()> {
    let columns = conn
        .prepare("PRAGMA table_info(automation_missions)")
        .context("failed to inspect automation_missions schema")?
        .query_map([], |row| row.get::<_, String>(1))
        .context("failed to enumerate automation_missions columns")?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read automation_missions columns")?;
    if !columns.iter().any(|column| column == "scopes_json") {
        conn.execute(
            "ALTER TABLE automation_missions ADD COLUMN scopes_json TEXT",
            [],
        )
        .context("failed to add automation mission scopes column")?;
    }
    Ok(())
}

fn now_iso() -> String {
    UtcTime::now().millis_z()
}

pub(crate) fn monotonic_definition_timestamp(
    conn: &Connection,
    automation_id: &str,
    candidate: &str,
) -> Result<String> {
    let mut latest = candidate.to_owned();
    let definition_timestamp = conn
        .query_row(
            "SELECT updated_at FROM automation_definitions WHERE id = ?1",
            [automation_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .context("failed to read automation definition timestamp")?;
    let event_timestamp = conn
        .query_row(
            "SELECT recorded_at
             FROM automation_events
             WHERE stream_kind = 'automation' AND stream_id = ?1
             ORDER BY recorded_at_millis DESC, sequence DESC
             LIMIT 1",
            [automation_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .context("failed to read automation event stream timestamp")?;
    for timestamp in [definition_timestamp, event_timestamp]
        .into_iter()
        .flatten()
    {
        latest = later_timestamp(&latest, &timestamp)?;
    }
    Ok(latest)
}

/// Routines only: a mission's internal definition is not a routine, so no
/// list or get returns it (see `missions`).
pub fn list_definitions(conn: &Connection) -> Result<Vec<RoutineRecord>> {
    list_definitions_with_tombstones(conn, false)
}

pub fn list_definitions_with_tombstones(
    conn: &Connection,
    include_tombstoned: bool,
) -> Result<Vec<RoutineRecord>> {
    let query = if include_tombstoned {
        "SELECT id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, updated_at
         FROM main.automation_definitions
         WHERE NOT EXISTS (
             SELECT 1 FROM main.automation_missions WHERE automation_id = automation_definitions.id
         )
         ORDER BY name ASC, id ASC"
    } else {
        "SELECT id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, updated_at
         FROM main.automation_definitions
         WHERE tombstoned_at IS NULL
           AND NOT EXISTS (
               SELECT 1 FROM main.automation_missions WHERE automation_id = automation_definitions.id
           )
         ORDER BY name ASC, id ASC"
    };
    let mut statement = conn
        .prepare(query)
        .context("failed to prepare routine list query")?;
    let rows = statement
        .query_map([], routine_record_from_row)
        .context("failed to list routine definitions")?;

    let mut records = Vec::new();
    for row in rows {
        records.push(row.context("failed to read routine row")?);
    }
    Ok(records)
}

pub fn get_definition(conn: &Connection, id: &str) -> Result<Option<RoutineRecord>> {
    get_definition_with_tombstone(conn, id, false)
}

pub fn get_definition_with_tombstone(
    conn: &Connection,
    id: &str,
    include_tombstoned: bool,
) -> Result<Option<RoutineRecord>> {
    let query = if include_tombstoned {
        "SELECT id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, updated_at
         FROM automation_definitions
         WHERE id = ?1
           AND NOT EXISTS (SELECT 1 FROM automation_missions WHERE automation_id = ?1)"
    } else {
        "SELECT id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, updated_at
         FROM automation_definitions
         WHERE id = ?1 AND tombstoned_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM automation_missions WHERE automation_id = ?1)"
    };
    let mut statement = conn
        .prepare(query)
        .context("failed to prepare routine get query")?;
    let mut rows = statement
        .query_map(params![id], routine_record_from_row)
        .context("failed to get routine definition")?;

    match rows.next() {
        Some(row) => Ok(Some(row.context("failed to read routine row")?)),
        None => Ok(None),
    }
}

/// The current definition `id` that a claimed occurrence dispatches: a
/// routine's, as [`get_definition`] reads it, or a mission's internal one,
/// which every routine read treats as absent.
pub(crate) fn get_dispatch_definition(
    conn: &Connection,
    id: &str,
) -> Result<Option<RoutineRecord>> {
    conn.query_row(
        "SELECT id, name, status, definition_json, revision, definition_digest, lifecycle_state,
                tombstoned_at, updated_at
         FROM automation_definitions
         WHERE id = ?1 AND tombstoned_at IS NULL",
        params![id],
        routine_record_from_row,
    )
    .optional()
    .context("failed to get the dispatched definition")
}

pub(crate) fn routine_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RoutineRecord> {
    Ok(RoutineRecord {
        id: row.get(0)?,
        name: row.get(1)?,
        status: row.get(2)?,
        definition_json: row.get(3)?,
        revision: revision_from_row(row, 4)?,
        definition_digest: row.get(5)?,
        lifecycle_state: row.get(6)?,
        tombstoned_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

pub fn insert_definition(
    conn: &Connection,
    definition: &RoutineDefinition,
) -> Result<RoutineRecord> {
    insert_definition_at(conn, definition, &now_iso())
}

/// Inserts `definition` as revision 1 with `created_at` and `updated_at` both
/// set to `at`, so an adopted command can stamp the row with its own
/// `adopted_at` instead of the wall clock.
pub fn insert_definition_at(
    conn: &Connection,
    definition: &RoutineDefinition,
    at: &str,
) -> Result<RoutineRecord> {
    let definition = definition
        .clone()
        .resolve_timezone_for_persistence()
        .map_err(anyhow::Error::msg)?;
    let now = at.to_owned();
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    conn.execute(
        "INSERT INTO automation_definitions
            (id, name, status, definition_json, revision, definition_digest, lifecycle_state,
             tombstoned_at, authority_version, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, NULL, 0, ?7, ?7)",
        params![
            definition.id,
            definition.name,
            status_text(definition.status),
            definition_json,
            definition_digest,
            lifecycle_state,
            now,
        ],
    )
    .context("failed to insert routine definition")?;
    Ok(RoutineRecord {
        id: definition.id.clone(),
        name: definition.name.clone(),
        status: status_text(definition.status).to_string(),
        definition_json,
        revision: 1,
        definition_digest: Some(definition_digest),
        lifecycle_state: lifecycle_state.to_string(),
        tombstoned_at: None,
        updated_at: now,
    })
}

#[doc(hidden)]
pub fn update_definition(
    conn: &Connection,
    definition: &RoutineDefinition,
) -> Result<Option<RoutineRecord>> {
    let definition = definition
        .clone()
        .resolve_timezone_for_persistence()
        .map_err(anyhow::Error::msg)?;
    let updated_at = now_iso();
    let definition_json =
        serde_json::to_string(&definition).context("failed to serialize routine definition")?;
    let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
    let lifecycle_state =
        super::contract::migration::lifecycle_state(status_text(definition.status));
    let changed = conn
        .execute(
            "UPDATE automation_definitions
             SET name = ?2,
                 status = ?3,
                 definition_json = ?4,
                 definition_digest = ?5,
                 lifecycle_state = ?6,
                 revision = revision + 1,
                 updated_at = ?7
             WHERE id = ?1 AND tombstoned_at IS NULL AND authority_version = 0",
            params![
                definition.id,
                definition.name,
                status_text(definition.status),
                definition_json,
                definition_digest,
                lifecycle_state,
                updated_at,
            ],
        )
        .context("failed to update routine definition")?;
    if changed == 0 {
        return Ok(None);
    }
    let record = get_definition(conn, &definition.id)?
        .ok_or_else(|| anyhow::anyhow!("routine vanished during update"))?;
    Ok(Some(record))
}

pub fn migrate_durable_local_timezones(conn: &Connection) -> Result<()> {
    let owns_transaction = conn.is_autocommit();
    if owns_transaction {
        conn.execute_batch("BEGIN IMMEDIATE")
            .context("failed to begin automation timezone migration transaction")?;
    } else {
        conn.execute_batch("SAVEPOINT coven_automation_timezone_migration")
            .context("failed to create automation timezone migration savepoint")?;
    }

    let result = migrate_durable_local_timezones_in_transaction(conn);
    match result {
        Ok(()) => {
            if owns_transaction {
                if let Err(error) = conn.execute_batch("COMMIT") {
                    let _ = conn.execute_batch("ROLLBACK");
                    return Err(error)
                        .context("failed to commit automation timezone migration transaction");
                }
            } else {
                if let Err(error) =
                    conn.execute_batch("RELEASE SAVEPOINT coven_automation_timezone_migration")
                {
                    let _ = conn.execute_batch(
                        "ROLLBACK TO SAVEPOINT coven_automation_timezone_migration;
                         RELEASE SAVEPOINT coven_automation_timezone_migration;",
                    );
                    return Err(error)
                        .context("failed to release automation timezone migration savepoint");
                }
            }
            Ok(())
        }
        Err(error) => {
            if owns_transaction {
                let _ = conn.execute_batch("ROLLBACK");
            } else {
                let _ = conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT coven_automation_timezone_migration;
                     RELEASE SAVEPOINT coven_automation_timezone_migration;",
                );
            }
            Err(error)
        }
    }
}

fn migrate_durable_local_timezones_in_transaction(conn: &Connection) -> Result<()> {
    conn.execute_batch(AUTOMATION_TIMEZONE_MIGRATIONS_SCHEMA_SQL)
        .context("failed to initialize automation timezone migration ledger")?;

    let rows: Vec<(String, u64, String, Option<String>, String)> = conn
        .prepare(
            "SELECT id, revision, definition_json, definition_digest,
                    CASE
                        WHEN tombstoned_at IS NULL THEN lifecycle_state
                        ELSE 'tombstoned'
                    END
             FROM automation_definitions
             ORDER BY id",
        )
        .context("failed to prepare durable local timezone migration")?
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                revision_from_row(row, 1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .context("failed to query durable local timezone definitions")?
        .collect::<rusqlite::Result<_>>()
        .context("failed to read durable local timezone definitions")?;

    let mut local_rows = Vec::new();
    for (id, revision, definition_json, definition_digest, lifecycle_state) in rows {
        if let Some(stored_digest) = definition_digest.as_deref() {
            let canonical_digest = super::contract::migration::definition_digest(&definition_json)
                .with_context(|| format!("failed to verify stored definition digest for `{id}`"))?;
            if stored_digest != canonical_digest {
                anyhow::bail!(
                    "automation definition `{id}` definition digest mismatch before timezone migration"
                );
            }
        }
        let Ok(definition) = serde_json::from_str::<Value>(&definition_json) else {
            continue;
        };
        if definition.get("timezone").and_then(Value::as_str) == Some("local") {
            local_rows.push((
                id,
                revision,
                definition_json,
                definition,
                definition_digest,
                lifecycle_state,
            ));
        }
    }
    if local_rows.is_empty() {
        return Ok(());
    }

    let resolved = RoutineTimezone::Local
        .resolve_for_persistence()
        .map_err(anyhow::Error::msg)?;
    let resolved_name = resolved.as_str();
    let migration_now = now_iso();

    for (
        id,
        from_revision,
        previous_definition_json,
        mut definition,
        previous_digest,
        lifecycle_state,
    ) in local_rows
    {
        let migrated_at = monotonic_definition_timestamp(conn, &id, &migration_now)?;
        definition["timezone"] = Value::String(resolved_name.to_string());
        let definition_json = serde_json::to_string(&definition)
            .with_context(|| format!("failed to serialize timezone migration for `{id}`"))?;
        let definition_digest = super::contract::migration::definition_digest(&definition_json)?;
        let to_revision = from_revision
            .checked_add(1)
            .context("automation definition revision overflow during timezone migration")?;
        let changed = conn
            .execute(
                "UPDATE automation_definitions
                 SET definition_json = ?2,
                     definition_digest = ?3,
                     revision = ?4,
                     updated_at = ?5
                 WHERE id = ?1
                   AND revision = ?6",
                params![
                    id,
                    definition_json,
                    definition_digest,
                    i64::try_from(to_revision)
                        .context("automation definition revision exceeds SQLite range")?,
                    migrated_at,
                    i64::try_from(from_revision)
                        .context("automation definition revision exceeds SQLite range")?,
                ],
            )
            .with_context(|| format!("failed to normalize durable local timezone for `{id}`"))?;
        anyhow::ensure!(
            changed == 1,
            "automation definition `{id}` changed during timezone migration"
        );
        conn.execute(
            "INSERT INTO automation_timezone_migrations (
                automation_id, from_revision, to_revision, from_timezone, to_timezone,
                previous_definition_json, previous_definition_digest, definition_digest,
                migrated_at
             ) VALUES (?1, ?2, ?3, 'local', ?4, ?5, ?6, ?7, ?8)",
            params![
                id,
                i64::try_from(from_revision)
                    .context("automation definition revision exceeds SQLite range")?,
                i64::try_from(to_revision)
                    .context("automation definition revision exceeds SQLite range")?,
                resolved_name,
                previous_definition_json,
                previous_digest,
                definition_digest,
                migrated_at,
            ],
        )
        .with_context(|| format!("failed to record timezone migration for `{id}`"))?;
        super::contract::events::append_migrated_definition_event(
            conn,
            super::contract::events::MigratedDefinitionEventInput {
                automation_id: &id,
                revision: to_revision,
                definition_digest: Some(&definition_digest),
                lifecycle_state: &lifecycle_state,
                migration: "local-timezone-normalization-v1",
                recorded_at: &migrated_at,
                observed_at: &migrated_at,
            },
        )
        .with_context(|| format!("failed to append timezone migration event for `{id}`"))?;
    }
    Ok(())
}

fn later_timestamp(left: &str, right: &str) -> Result<String> {
    let left_instant =
        crate::timestamp::parse_rfc3339(left).context("migration timestamp is invalid")?;
    let right_instant = crate::timestamp::parse_rfc3339(right)
        .context("stored automation definition timestamp is invalid")?;
    Ok(if right_instant > left_instant {
        right.to_owned()
    } else {
        left.to_owned()
    })
}

#[cfg(test)]
pub(crate) fn remove_definition_for_test(conn: &Connection, id: &str) -> Result<bool> {
    let changed = conn
        .execute(
            "DELETE FROM automation_definitions WHERE id = ?1",
            params![id],
        )
        .context("failed to delete routine definition")?;
    Ok(changed > 0)
}

fn status_text(status: super::definition::RoutineStatus) -> &'static str {
    match status {
        super::definition::RoutineStatus::Active => "ACTIVE",
        super::definition::RoutineStatus::Paused => "PAUSED",
        super::definition::RoutineStatus::Disabled => "DISABLED",
    }
}
