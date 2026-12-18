//! Occurrence planning with misfire-latest semantics (coven#816).
//!
//! The planner walks each ACTIVE routine's schedule forward from a bounded
//! lookback and plans exactly the latest due slot: if the daemon was down
//! for three days of a daily routine, only the most recent missed slot is
//! fenced — earlier slots are collapsed, never backfilled. The
//! `UNIQUE(automation_id, scheduled_for)` fence makes planning idempotent
//! across ticks, replicas, and restarts.

use crate::timestamp::Rfc3339;
use crate::timestamp::UtcTime;
use std::collections::BTreeSet;

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

use super::definition::{RoutineDefinition, RoutineStatus};
use crate::automations::schedule::next_due;

pub const AUTOMATION_OCCURRENCES_SCHEMA_SQL: &str = "
    CREATE TABLE IF NOT EXISTS automation_occurrences (
        id TEXT PRIMARY KEY NOT NULL,
        automation_id TEXT NOT NULL,
        automation_revision INTEGER NOT NULL DEFAULT 1 CHECK (automation_revision >= 1),
        definition_digest TEXT,
        scheduled_for TEXT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'scheduled',
        state TEXT NOT NULL DEFAULT 'planned',
        lease_owner TEXT,
        lease_expires_at TEXT,
        scheduler_generation INTEGER CHECK (scheduler_generation IS NULL OR scheduler_generation >= 1),
        attempt INTEGER NOT NULL DEFAULT 0,
        failure_reason TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE(automation_id, scheduled_for)
    );

    CREATE INDEX IF NOT EXISTS idx_automation_occurrences_scheduled
        ON automation_occurrences(automation_id, scheduled_for);

    -- occurrence.history.v1 orders by this instant key (inspection::history_sort_key).
    CREATE INDEX IF NOT EXISTS idx_automation_occurrences_history
        ON automation_occurrences(automation_id, (substr(scheduled_for, 1, 19) || '.' || substr(rtrim(substr(scheduled_for, 21), 'Z') || '000000000', 1, 9) || 'Z') DESC, id DESC);

    -- Lease inspection pages only current metadata, without scanning history.
    CREATE INDEX IF NOT EXISTS idx_automation_occurrences_leases
        ON automation_occurrences(id)
        WHERE lease_owner IS NOT NULL OR lease_expires_at IS NOT NULL;
    CREATE INDEX IF NOT EXISTS idx_automation_occurrences_leases_by_automation
        ON automation_occurrences(automation_id, id)
        WHERE lease_owner IS NOT NULL OR lease_expires_at IS NOT NULL;

    CREATE INDEX IF NOT EXISTS idx_automation_occurrences_state
        ON automation_occurrences(state, lease_expires_at);

    CREATE INDEX IF NOT EXISTS idx_automation_definitions_planning
        ON automation_definitions(name, id)
        WHERE tombstoned_at IS NULL;

    CREATE TABLE IF NOT EXISTS automation_scheduler_planning_cursor (
        id INTEGER PRIMARY KEY NOT NULL CHECK (id = 1),
        after_name TEXT,
        after_definition_id TEXT,
        revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
        CHECK (
            (after_name IS NULL AND after_definition_id IS NULL)
            OR (after_name IS NOT NULL AND after_definition_id IS NOT NULL)
        )
    );

    INSERT OR IGNORE INTO automation_scheduler_planning_cursor
        (id, after_name, after_definition_id)
    VALUES (1, NULL, NULL);
";

/// Migrates the occurrence source discriminator inside the store
/// initialization transaction owned by `initialize_store`.
pub fn ensure_occurrence_kind(conn: &Connection) -> Result<()> {
    let columns = conn
        .prepare("PRAGMA table_info(automation_occurrences)")
        .context("failed to inspect automation_occurrences schema")?
        .query_map([], |row| row.get::<_, String>(1))
        .context("failed to query automation_occurrences schema")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read automation_occurrences schema")?;
    if !columns.iter().any(|column| column == "kind") {
        conn.execute(
            "ALTER TABLE automation_occurrences
             ADD COLUMN kind TEXT NOT NULL DEFAULT 'scheduled'",
            [],
        )
        .context("failed to add automation_occurrences.kind")?;

        let rows: Vec<(String, String, String)> = {
            let mut statement = conn
                .prepare("SELECT id, automation_id, scheduled_for FROM automation_occurrences")
                .context("failed to prepare automation occurrence migration")?;
            let rows = statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .context("failed to query automation occurrences for migration")?
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("failed to read automation occurrences for migration")?;
            rows
        };
        for (id, automation_id, scheduled_for) in rows {
            let scheduled_at = crate::timestamp::parse_rfc3339(&scheduled_for)
                .with_context(|| format!("occurrence `{id}` has invalid scheduled_for"))?;
            let scheduled_id = format!("{automation_id}-{}", scheduled_at.timestamp_millis());
            if id == scheduled_id {
                continue;
            }
            conn.execute(
                "UPDATE automation_occurrences
                 SET kind = 'manual', scheduled_for = ?2
                 WHERE id = ?1",
                params![id, scheduled_at.nanos_z()],
            )
            .with_context(|| format!("failed to migrate manual occurrence `{id}`"))?;
        }
    }
    if !columns
        .iter()
        .any(|column| column == "scheduler_generation")
    {
        conn.execute(
            "ALTER TABLE automation_occurrences
             ADD COLUMN scheduler_generation INTEGER
             CHECK (scheduler_generation IS NULL OR scheduler_generation >= 1)",
            [],
        )
        .context("failed to add automation_occurrences.scheduler_generation")?;
    }
    Ok(())
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlanTickReport {
    pub planned: Vec<String>,
    pub already_fenced: usize,
    pub paused_skipped: usize,
    pub failed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedOccurrence {
    pub id: String,
    pub automation_id: String,
    pub scheduled_for: String,
    pub state: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TickReport {
    pub planned: Vec<String>,
    pub already_fenced: usize,
    pub paused_skipped: usize,
    pub recovered: usize,
    pub claimed: Vec<String>,
    pub failed: Vec<String>,
}

#[doc(hidden)]
pub const SCHEDULER_PASS_BATCH_LIMIT: usize = 64;

#[doc(hidden)]
pub fn supersede_stale_misfires(
    conn: &Connection,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<()> {
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("failed to begin bounded misfire supersession transaction")?;
    let limit = i64::try_from(SCHEDULER_PASS_BATCH_LIMIT)
        .context("automation scheduler batch limit exceeds SQLite range")?;
    transaction
        .execute(
            "WITH stale_occurrences(id) AS (
                 SELECT occurrence.id
                 FROM automation_occurrences AS occurrence
                 WHERE occurrence.state = 'planned'
                   AND occurrence.scheduled_for <= ?1
                   AND NOT EXISTS (
                       SELECT 1
                       FROM automation_runs
                       WHERE automation_runs.occurrence_id = occurrence.id
                         AND automation_runs.status = 'running'
                   )
                   AND occurrence.scheduled_for < (
                       SELECT MAX(candidate.scheduled_for)
                       FROM automation_occurrences AS candidate
                       WHERE candidate.automation_id = occurrence.automation_id
                         AND candidate.state = 'planned'
                         AND candidate.scheduled_for <= ?1
                   )
                 ORDER BY occurrence.scheduled_for ASC, occurrence.id ASC
                 LIMIT ?2
             )
             UPDATE automation_occurrences
             SET state = 'skipped',
                 failure_reason = 'superseded by latest misfire policy',
                 updated_at = ?1
             WHERE id IN (SELECT id FROM stale_occurrences)
               AND (
                   ?3 IS NULL
                   OR EXISTS (
                       SELECT 1
                       FROM automation_scheduler_authority
                       WHERE id = 1 AND owner_id = ?4 AND generation = ?3
                   )
               )",
            params![
                iso(now),
                limit,
                scheduler_fence.map(|fence| fence.generation()),
                scheduler_fence.map(|fence| fence.owner_id()),
            ],
        )
        .context("failed to supersede bounded stale occurrence fences")?;
    if let Some(fence) = scheduler_fence {
        let current: bool = transaction
            .query_row(
                "SELECT EXISTS(
                    SELECT 1
                    FROM automation_scheduler_authority
                    WHERE id = 1 AND owner_id = ?1 AND generation = ?2
                )",
                params![fence.owner_id(), fence.generation()],
                |row| row.get(0),
            )
            .context("failed to verify scheduler authority after misfire supersession")?;
        anyhow::ensure!(current, "automations scheduler fence is stale");
    }
    transaction
        .commit()
        .context("failed to commit bounded misfire supersession")?;
    Ok(())
}

#[doc(hidden)]
pub const OCCURRENCE_TERMINAL_STATES: [&str; 3] = ["succeeded", "failed", "cancelled"];

/// Claims the earliest due PLANNED occurrence for a routine with a bounded
/// lease. Returns the claimed occurrence id, or `None` when nothing is due.
/// The compare-and-set WHERE clause makes claims race-safe across callers.
///
/// The runner (coven#816 part 4) is the production caller; until then tests
/// and the daemon tick exercise the path directly.
pub fn claim_due_occurrence(
    conn: &Connection,
    automation_id: &str,
    owner: &str,
    lease_minutes: i64,
    now: UtcTime,
) -> Result<Option<String>, String> {
    claim_due_occurrence_inner(conn, automation_id, owner, lease_minutes, now, None, true)
}

#[doc(hidden)]
pub fn claim_due_occurrence_with_scheduler_fence(
    conn: &Connection,
    automation_id: &str,
    owner: &str,
    lease_minutes: i64,
    now: UtcTime,
    fence: &super::leadership::SchedulerFence,
) -> Result<Option<String>, String> {
    claim_due_occurrence_inner(
        conn,
        automation_id,
        owner,
        lease_minutes,
        now,
        Some(fence),
        false,
    )
}

#[doc(hidden)]
pub fn claim_due_occurrence_inner(
    conn: &Connection,
    automation_id: &str,
    owner: &str,
    lease_minutes: i64,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
    supersede_stale: bool,
) -> Result<Option<String>, String> {
    if lease_minutes <= 0 || lease_minutes > 24 * 60 {
        return Err("lease minutes must be 1..=1440".to_string());
    }
    let expires = now + jiff::SignedDuration::from_mins(lease_minutes);
    let now_iso = iso(now);
    let expires_iso = iso(expires);
    let transaction = conn
        .unchecked_transaction()
        .map_err(|error| format!("failed to start occurrence claim transaction: {error}"))?;
    if supersede_stale {
        transaction
            .execute(
                "WITH stale_occurrences(id) AS (
                     SELECT occurrence.id
                     FROM automation_occurrences AS occurrence
                     WHERE occurrence.automation_id = ?1
                       AND occurrence.state = 'planned'
                       AND occurrence.scheduled_for <= ?2
                       AND NOT EXISTS (
                           SELECT 1 FROM automation_runs
                           WHERE automation_runs.occurrence_id = occurrence.id
                             AND automation_runs.status = 'running'
                       )
                       AND occurrence.scheduled_for < (
                           SELECT MAX(candidate.scheduled_for)
                           FROM automation_occurrences AS candidate
                           WHERE candidate.automation_id = ?1
                             AND candidate.state = 'planned'
                             AND candidate.scheduled_for <= ?2
                       )
                     ORDER BY occurrence.scheduled_for ASC, occurrence.id ASC
                     LIMIT ?5
                 )
                 UPDATE automation_occurrences
                 SET state = 'skipped',
                     failure_reason = 'superseded by latest misfire policy',
                     updated_at = ?2
                 WHERE id IN (SELECT id FROM stale_occurrences)
                   AND (
                       ?3 IS NULL
                       OR EXISTS (
                           SELECT 1
                           FROM automation_scheduler_authority
                           WHERE id = 1 AND owner_id = ?4 AND generation = ?3
                       )
                   )",
                params![
                    automation_id,
                    now_iso,
                    scheduler_fence.map(|fence| fence.generation()),
                    scheduler_fence.map(|fence| fence.owner_id()),
                    i64::try_from(SCHEDULER_PASS_BATCH_LIMIT)
                        .map_err(|_| "automation scheduler batch limit exceeds SQLite range")?,
                ],
            )
            .map_err(|error| format!("failed to supersede stale occurrence fences: {error}"))?;
    }
    let stale_remains: bool = transaction
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_occurrences AS occurrence
                WHERE occurrence.automation_id = ?1
                  AND occurrence.state = 'planned'
                  AND occurrence.scheduled_for <= ?2
                  AND NOT EXISTS (
                      SELECT 1 FROM automation_runs
                      WHERE automation_runs.occurrence_id = occurrence.id
                        AND automation_runs.status = 'running'
                  )
                  AND occurrence.scheduled_for < (
                      SELECT MAX(candidate.scheduled_for)
                      FROM automation_occurrences AS candidate
                      WHERE candidate.automation_id = ?1
                        AND candidate.state = 'planned'
                        AND candidate.scheduled_for <= ?2
                  )
             )",
            params![automation_id, now_iso],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect stale occurrence fences: {error}"))?;
    if stale_remains {
        if let Some(fence) = scheduler_fence {
            let current = fence.is_current(&transaction).map_err(|error| {
                format!("failed to verify automations scheduler fence: {error:#}")
            })?;
            if !current {
                return Err("automations scheduler fence is stale".to_string());
            }
        }
        transaction
            .commit()
            .map_err(|error| format!("failed to commit bounded misfire supersession: {error}"))?;
        return Ok(None);
    }
    let changed = transaction
        .execute(
            "UPDATE automation_occurrences
             SET state = 'claimed',
                 lease_owner = ?3,
                 lease_expires_at = ?4,
                 scheduler_generation = ?5,
                 attempt = attempt + 1,
                 updated_at = ?2
             WHERE automation_id = ?1
               AND state = 'planned'
               AND scheduled_for <= ?2
               AND (
                   ?5 IS NULL
                   OR EXISTS (
                       SELECT 1
                       FROM automation_scheduler_authority
                       WHERE id = 1 AND owner_id = ?6 AND generation = ?5
                   )
               )
               AND NOT EXISTS (
                   SELECT 1 FROM automation_occurrences
                   WHERE automation_id = ?1 AND state IN ('claimed', 'running')
               )
               AND NOT EXISTS (
                   SELECT 1 FROM automation_runs
                   WHERE automation_id = ?1
                     AND status = 'running'
                     AND occurrence_id IS NOT automation_occurrences.id
               )
               AND NOT EXISTS (
                   SELECT 1
                   FROM automation_runs AS retry_run
                   JOIN automation_attempts AS retry_attempt
                     ON retry_attempt.run_id = retry_run.id
                   WHERE retry_run.occurrence_id = automation_occurrences.id
                     AND retry_run.status = 'running'
                     AND retry_attempt.state = 'adopted'
                     AND (
                         retry_attempt.not_before > ?2
                         OR retry_run.timeout_at <= ?2
                     )
               )
               AND id = (
                   SELECT id FROM automation_occurrences
                   WHERE automation_occurrences.automation_id = ?1
                     AND automation_occurrences.state = 'planned'
                     AND automation_occurrences.scheduled_for <= ?2
                     AND NOT EXISTS (
                         SELECT 1 FROM automation_runs
                         WHERE automation_runs.automation_id = ?1
                           AND automation_runs.status = 'running'
                           AND automation_runs.occurrence_id
                               IS NOT automation_occurrences.id
                     )
                     AND NOT EXISTS (
                         SELECT 1
                         FROM automation_runs AS retry_run
                         JOIN automation_attempts AS retry_attempt
                           ON retry_attempt.run_id = retry_run.id
                         WHERE retry_run.occurrence_id = automation_occurrences.id
                           AND retry_run.status = 'running'
                           AND retry_attempt.state = 'adopted'
                           AND (
                               retry_attempt.not_before > ?2
                               OR retry_run.timeout_at <= ?2
                           )
                     )
                   ORDER BY scheduled_for DESC
                   LIMIT 1
               )",
            params![
                automation_id,
                now_iso,
                owner,
                expires_iso,
                scheduler_fence.map(|fence| fence.generation()),
                scheduler_fence.map(|fence| fence.owner_id()),
            ],
        )
        .map_err(|error| format!("failed to claim occurrence: {error}"))?;
    if changed == 0 {
        if let Some(fence) = scheduler_fence {
            let current: bool = transaction
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1
                        FROM automation_scheduler_authority
                        WHERE id = 1 AND owner_id = ?1 AND generation = ?2
                    )",
                    params![fence.owner_id(), fence.generation()],
                    |row| row.get(0),
                )
                .map_err(|error| {
                    format!("failed to verify automations scheduler fence: {error}")
                })?;
            if !current {
                return Err("automations scheduler fence is stale".to_string());
            }
        }
        transaction
            .commit()
            .map_err(|error| format!("failed to commit occurrence claim: {error}"))?;
        return Ok(None);
    }
    let id: String = transaction
        .query_row(
            "SELECT id FROM automation_occurrences WHERE automation_id = ?1 AND state = 'claimed' AND lease_owner = ?2 ORDER BY scheduled_for DESC LIMIT 1",
            params![automation_id, owner],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to read claim: {error}"))?;
    let retry_run_exists: bool = transaction
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_runs AS r
                JOIN automation_attempts AS a ON a.run_id = r.id
                WHERE r.occurrence_id = ?1
                  AND r.status = 'running'
                  AND a.state = 'adopted'
            )",
            [&id],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to inspect claimed retry attempt: {error}"))?;
    if retry_run_exists {
        let rebound = transaction
            .execute(
                "UPDATE automation_attempts
                 SET occurrence_fence_generation = (
                     SELECT attempt FROM automation_occurrences WHERE id = ?1
                 )
                 WHERE occurrence_id = ?1
                   AND state = 'adopted'
                   AND not_before <= ?2",
                params![id, now_iso],
            )
            .map_err(|error| format!("failed to bind retry attempt to claim fence: {error}"))?;
        if rebound != 1 {
            return Err("claimed retry attempt changed before fence binding".to_string());
        }
    }
    transaction
        .commit()
        .map_err(|error| format!("failed to commit occurrence claim: {error}"))?;
    Ok(Some(id))
}

/// Creates a manually requested occurrence already claimed by its caller.
/// The single insert prevents a scheduler connection from claiming the row
/// between manual fencing and ownership publication.
pub fn insert_claimed_occurrence(
    conn: &Connection,
    occurrence_id: &str,
    automation_id: &str,
    owner: &str,
    lease_minutes: i64,
    now: UtcTime,
) -> Result<bool, String> {
    if lease_minutes <= 0 || lease_minutes > 24 * 60 {
        return Err("lease minutes must be 1..=1440".to_string());
    }
    let expires = now + jiff::SignedDuration::from_mins(lease_minutes);
    let now_iso = iso(now);
    let manual_scheduled_for = now.nanos_z();
    let expires_iso = iso(expires);
    conn.execute(
        "INSERT OR IGNORE INTO automation_occurrences
            (id, automation_id, automation_revision, definition_digest, scheduled_for, kind,
             state, lease_owner, lease_expires_at, attempt, created_at, updated_at)
         SELECT ?1, ?2, definition.revision, definition.definition_digest, ?5, 'manual',
                'claimed', ?3, ?4, 1, ?6, ?6
         FROM automation_definitions AS definition
         WHERE NOT EXISTS (
             SELECT 1 FROM automation_occurrences
             WHERE automation_id = ?2 AND state IN ('claimed', 'running')
         )
           AND NOT EXISTS (
             SELECT 1 FROM automation_runs
             WHERE automation_id = ?2 AND status = 'running'
         )
           AND definition.id = ?2
           AND definition.tombstoned_at IS NULL
           AND definition.definition_digest IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM automation_retry_state
               WHERE automation_id = ?2 AND quarantined_at IS NOT NULL
           )",
        params![
            occurrence_id,
            automation_id,
            owner,
            expires_iso,
            manual_scheduled_for,
            now_iso
        ],
    )
    .map(|inserted| inserted == 1)
    .map_err(|error| format!("failed to insert claimed occurrence `{occurrence_id}`: {error}"))
}

/// Marks pre-dispatch claims whose lease has expired as failed. Once runtime
/// ownership is published, only terminal session evidence may settle the
/// occurrence; an execution lease is not completion evidence.
pub fn recover_expired_leases(conn: &Connection, now: UtcTime) -> Result<usize, String> {
    let now_iso = iso(now);
    let changed = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'failed',
                 failure_reason = 'lease expired',
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?1
             WHERE state = 'claimed'
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at <= ?1
               AND NOT EXISTS (
                   SELECT 1 FROM automation_runs
                   WHERE automation_runs.occurrence_id = automation_occurrences.id
                     AND automation_runs.status = 'running'
               )",
            params![now_iso],
        )
        .map_err(|error| format!("failed to recover expired leases: {error}"))?;
    Ok(changed)
}

#[doc(hidden)]
pub fn recover_expired_leases_with_scheduler_fence(
    conn: &Connection,
    now: UtcTime,
    fence: &super::leadership::SchedulerFence,
) -> Result<usize, String> {
    let now_iso = iso(now);
    let changed = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'failed',
                 failure_reason = 'lease expired',
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?1
             WHERE state = 'claimed'
               AND (
                   (lease_owner = 'daemon' AND scheduler_generation = ?2)
                   OR (kind = 'manual' AND scheduler_generation IS NULL)
               )
               AND lease_expires_at IS NOT NULL
               AND lease_expires_at <= ?1
               AND EXISTS (
                   SELECT 1
                   FROM automation_scheduler_authority
                   WHERE id = 1 AND owner_id = ?3 AND generation = ?2
               )
               AND NOT EXISTS (
                   SELECT 1 FROM automation_runs
                   WHERE automation_runs.occurrence_id = automation_occurrences.id
                     AND automation_runs.status = 'running'
               )",
            params![now_iso, fence.generation(), fence.owner_id()],
        )
        .map_err(|error| format!("failed to recover expired scheduler leases: {error}"))?;
    if changed == 0
        && !fence
            .is_current(conn)
            .map_err(|error| format!("failed to verify automations scheduler fence: {error:#}"))?
    {
        return Err("automations scheduler fence is stale".to_string());
    }
    Ok(changed)
}

/// Finalizes an occurrence into a terminal state. Releasing a PLANNED
/// occurrence is refused — only claimed work can settle.
pub fn settle_occurrence(
    conn: &Connection,
    occurrence_id: &str,
    terminal_state: &str,
    failure_reason: Option<&str>,
    now: UtcTime,
) -> Result<bool, String> {
    if !OCCURRENCE_TERMINAL_STATES.contains(&terminal_state) {
        return Err(format!(
            "terminal state must be one of {OCCURRENCE_TERMINAL_STATES:?}"
        ));
    }
    let now_iso = iso(now);
    let changed = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = ?2,
                 failure_reason = ?3,
                 lease_owner = NULL,
                 lease_expires_at = NULL,
                 updated_at = ?4
             WHERE id = ?1 AND state IN ('claimed', 'running', 'recovery_required')",
            params![occurrence_id, terminal_state, failure_reason, now_iso],
        )
        .map_err(|error| format!("failed to settle occurrence: {error}"))?;
    Ok(changed > 0)
}

/// Publishes runtime ownership for a claimed occurrence without settling it.
/// The lease remains attached until terminal session evidence is reconciled.
pub fn mark_occurrence_running(
    conn: &Connection,
    occurrence_id: &str,
    now: UtcTime,
) -> Result<bool, String> {
    let changed = conn
        .execute(
            "UPDATE automation_occurrences
             SET state = 'running', updated_at = ?2
             WHERE id = ?1 AND state = 'claimed'",
            params![occurrence_id, iso(now)],
        )
        .map_err(|error| format!("failed to mark occurrence running: {error}"))?;
    Ok(changed > 0)
}

/// One full tick: plan due slots, recover expired leases, then claim the
/// earliest due occurrence of every ACTIVE routine that has one.
pub fn tick(conn: &Connection, now: UtcTime) -> Result<TickReport> {
    tick_inner(conn, now, None)
}

#[doc(hidden)]
pub fn tick_with_scheduler_fence(
    conn: &Connection,
    now: UtcTime,
    fence: &super::leadership::SchedulerFence,
) -> Result<TickReport> {
    if !fence.is_current(conn)? {
        anyhow::bail!("automations scheduler fence is stale");
    }
    let stale_recovered = recover_stale_scheduler_claims(conn, fence, now)?;
    let mut report = tick_inner(conn, now, Some(fence))?;
    report.recovered += stale_recovered;
    Ok(report)
}

// Shared with observation only; reading these rows never grants a scheduler fence.
#[doc(hidden)]
pub const STALE_SCHEDULER_CLAIMS_PREDICATE: &str = "state = 'claimed'
           AND lease_owner = 'daemon'
           AND scheduler_generation IS NOT ?1
           AND EXISTS (
               SELECT 1
               FROM main.automation_scheduler_authority
               WHERE id = 1 AND owner_id = ?3 AND generation = ?1
           )
           AND NOT EXISTS (
               SELECT 1 FROM main.automation_runs
               WHERE automation_runs.occurrence_id = automation_occurrences.id
           )";

#[derive(Debug)]
#[doc(hidden)]
pub enum RecordedSchedulerAuthority {
    Unobserved { generation: Option<u64> },
    InvalidMetadata,
    Observed(RecordedAssignedAuthority),
}

/// The caller owns the read snapshot. This returns only non-authorizing numeric
/// observations; it never constructs SchedulerFence or acquires its OS lock.
#[doc(hidden)]
pub fn recorded_scheduler_authority(conn: &Connection) -> Result<RecordedSchedulerAuthority> {
    let raw: Option<(Option<i64>, i64, Option<Vec<u8>>)> = conn
        .query_row(
            "SELECT CASE WHEN typeof(generation) = 'integer'
                        AND generation BETWEEN 0 AND 9007199254740991 THEN generation END,
                CASE typeof(owner_id) WHEN 'null' THEN 0 WHEN 'text' THEN 1 ELSE -1 END,
                substr(CAST(owner_id AS BLOB), 1, 513)
         FROM main.automation_scheduler_authority WHERE id = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .context("failed to inspect recorded scheduler metadata")?;
    let Some((generation, kind, owner)) = raw else {
        return Ok(RecordedSchedulerAuthority::Unobserved { generation: None });
    };
    let Some(generation) = generation else {
        return Ok(RecordedSchedulerAuthority::InvalidMetadata);
    };
    if kind == 0 && owner.is_none() {
        return Ok(RecordedSchedulerAuthority::Unobserved {
            generation: Some(generation as u64),
        });
    }
    let Some(owner) = owner.filter(|value| !value.is_empty() && value.len() <= 512) else {
        return Ok(RecordedSchedulerAuthority::InvalidMetadata);
    };
    let Ok(owner) = std::str::from_utf8(&owner) else {
        return Ok(RecordedSchedulerAuthority::InvalidMetadata);
    };
    if kind != 1 || generation == 0 || owner.trim() != owner || owner.chars().any(char::is_control)
    {
        return Ok(RecordedSchedulerAuthority::InvalidMetadata);
    }
    Ok(RecordedSchedulerAuthority::Observed(
        RecordedAssignedAuthority {
            generation: generation as u64,
            owner: owner.to_owned(),
        },
    ))
}

// Private bounded owner metadata is retained only for the read query below.
// It is never serialized, returned in diagnostics, or converted to a fence.
#[derive(Debug)]
#[doc(hidden)]
pub struct RecordedAssignedAuthority {
    #[doc(hidden)]
    pub generation: u64,
    #[doc(hidden)]
    pub owner: String,
}

impl RecordedAssignedAuthority {
    #[doc(hidden)]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[doc(hidden)]
    pub fn mismatched_claim_count(&self, conn: &Connection) -> Result<u64> {
        let generation =
            i64::try_from(self.generation).context("invalid recorded scheduler generation")?;
        let count: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM main.automation_occurrences WHERE {STALE_SCHEDULER_CLAIMS_PREDICATE}"),
            params![generation, rusqlite::types::Null, self.owner], |row| row.get(0),
        ).context("failed to count recorded scheduler claim mismatches")?;
        let count = u64::try_from(count).context("invalid recorded scheduler claim count")?;
        anyhow::ensure!(
            count <= 9_007_199_254_740_991,
            "recorded scheduler claim count exceeds supported range"
        );
        Ok(count)
    }
}

#[doc(hidden)]
pub fn recover_stale_scheduler_claims(
    conn: &Connection,
    fence: &super::leadership::SchedulerFence,
    now: UtcTime,
) -> Result<usize> {
    let recovered = conn
        .execute(
            &format!(
                "UPDATE automation_occurrences
         SET state = 'planned',
             lease_owner = NULL,
             lease_expires_at = NULL,
             scheduler_generation = NULL,
             failure_reason = NULL,
             updated_at = ?2
         WHERE {STALE_SCHEDULER_CLAIMS_PREDICATE}"
            ),
            params![fence.generation(), iso(now), fence.owner_id()],
        )
        .context("failed to recover stale scheduler claims")?;
    if recovered == 0 && !fence.is_current(conn)? {
        anyhow::bail!("automations scheduler fence is stale");
    }
    Ok(recovered)
}

#[doc(hidden)]
pub fn tick_inner(
    conn: &Connection,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<TickReport> {
    let planning = plan_bounded_definition_page(conn, now, scheduler_fence)?;
    let mut report = TickReport {
        planned: planning.report.planned,
        already_fenced: planning.report.already_fenced,
        paused_skipped: planning.report.paused_skipped,
        failed: planning.report.failed,
        ..TickReport::default()
    };

    report.recovered = match scheduler_fence {
        Some(fence) => recover_expired_leases_with_scheduler_fence(conn, now, fence)
            .map_err(anyhow::Error::msg)?,
        None => recover_expired_leases(conn, now).unwrap_or(0),
    };

    supersede_stale_misfires(conn, now, scheduler_fence)?;
    for eligible in eligible_occurrences_for_active_definition_ids(
        conn,
        now,
        SCHEDULER_PASS_BATCH_LIMIT,
        &planning.claimable_definition_ids,
        None,
    )? {
        let claimed = match scheduler_fence {
            Some(fence) => claim_due_occurrence_with_scheduler_fence(
                conn,
                &eligible.automation_id,
                "daemon",
                60,
                now,
                fence,
            ),
            None => claim_due_occurrence(conn, &eligible.automation_id, "daemon", 60, now),
        };
        match claimed {
            Ok(Some(id)) => report.claimed.push(id),
            Ok(None) => {}
            Err(error) => report
                .failed
                .push(format!("{}: {error}", eligible.automation_id)),
        }
    }

    let paused: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM automation_definitions WHERE status = 'PAUSED'",
            [],
            |row| row.get(0),
        )
        .context("failed to count paused routines")?;
    report.paused_skipped = paused as usize;

    Ok(report)
}

#[doc(hidden)]
pub fn iso(instant: UtcTime) -> String {
    instant.millis_z()
}

#[derive(Debug)]
#[doc(hidden)]
pub struct PlanningDefinitionRow {
    #[doc(hidden)]
    pub id: String,
    #[doc(hidden)]
    pub name: String,
    #[doc(hidden)]
    pub status: String,
    #[doc(hidden)]
    pub definition_json: String,
    #[doc(hidden)]
    pub quarantined: bool,
}

impl PlanningDefinitionRow {
    #[doc(hidden)]
    pub fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            status: row.get(2)?,
            definition_json: row.get(3)?,
            quarantined: row.get(4)?,
        })
    }
}

#[derive(Debug)]
#[doc(hidden)]
pub struct PlanningDefinitionPage {
    #[doc(hidden)]
    pub rows: Vec<PlanningDefinitionRow>,
    #[doc(hidden)]
    pub start_cursor: PlanningCursor,
    #[doc(hidden)]
    pub rotating: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct PlanningCursor {
    #[doc(hidden)]
    pub after: Option<(String, String)>,
    #[doc(hidden)]
    pub revision: i64,
}

#[doc(hidden)]
pub fn read_planning_cursor(conn: &Connection) -> Result<PlanningCursor> {
    let cursor: Option<(Option<String>, Option<String>, i64)> = conn
        .query_row(
            "SELECT after_name, after_definition_id, revision
             FROM automation_scheduler_planning_cursor
             WHERE id = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get(2)?,
                ))
            },
        )
        .optional()
        .context("failed to read automation planning cursor")?;
    Ok(cursor.map_or(
        PlanningCursor {
            after: None,
            revision: 0,
        },
        |cursor| PlanningCursor {
            after: cursor.0.zip(cursor.1),
            revision: cursor.2,
        },
    ))
}

#[doc(hidden)]
pub fn query_planning_rows<P>(
    conn: &Connection,
    sql: &str,
    parameters: P,
) -> Result<Vec<PlanningDefinitionRow>>
where
    P: rusqlite::Params,
{
    let mut statement = conn
        .prepare(sql)
        .context("failed to prepare bounded automation planning page")?;
    let rows = statement
        .query_map(parameters, PlanningDefinitionRow::from_row)
        .context("failed to query bounded automation planning page")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read bounded automation planning page")
}

#[doc(hidden)]
pub const PLANNING_ROW_SELECT: &str = "
    SELECT definition.id,
           definition.name,
           definition.status,
           definition.definition_json,
           EXISTS (
               SELECT 1
               FROM automation_retry_state AS retry_state
               WHERE retry_state.automation_id = definition.id
                 AND retry_state.quarantined_at IS NOT NULL
           )
    FROM automation_definitions AS definition
";

#[doc(hidden)]
pub fn planning_definition_page(conn: &Connection) -> Result<PlanningDefinitionPage> {
    let cursor = read_planning_cursor(conn)?;
    let probe_limit = i64::try_from(SCHEDULER_PASS_BATCH_LIMIT + 1)
        .context("automation planning probe limit exceeds SQLite range")?;
    let mut rows = if let Some((after_name, after_id)) = cursor.after.as_ref() {
        query_planning_rows(
            conn,
            &format!(
                "{PLANNING_ROW_SELECT}
                 WHERE definition.tombstoned_at IS NULL
                   AND (definition.name, definition.id) > (?1, ?2)
                 ORDER BY definition.name ASC, definition.id ASC
                 LIMIT ?3"
            ),
            params![after_name, after_id, probe_limit],
        )?
    } else {
        query_planning_rows(
            conn,
            &format!(
                "{PLANNING_ROW_SELECT}
                 WHERE definition.tombstoned_at IS NULL
                 ORDER BY definition.name ASC, definition.id ASC
                 LIMIT ?1"
            ),
            [probe_limit],
        )?
    };
    if let Some((after_name, after_id)) = cursor.after.as_ref() {
        if rows.len() <= SCHEDULER_PASS_BATCH_LIMIT {
            let remaining = SCHEDULER_PASS_BATCH_LIMIT + 1 - rows.len();
            let remaining = i64::try_from(remaining)
                .context("automation planning wrap limit exceeds SQLite range")?;
            rows.extend(query_planning_rows(
                conn,
                &format!(
                    "{PLANNING_ROW_SELECT}
                     WHERE definition.tombstoned_at IS NULL
                       AND (definition.name, definition.id) < (?1, ?2)
                     ORDER BY definition.name ASC, definition.id ASC
                     LIMIT ?3"
                ),
                params![after_name, after_id, remaining],
            )?);
        }
    }
    let cursor_exists = if let Some((after_name, after_id)) = cursor.after.as_ref() {
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM automation_definitions
                WHERE tombstoned_at IS NULL AND name = ?1 AND id = ?2
             )",
            params![after_name, after_id],
            |row| row.get::<_, bool>(0),
        )
        .context("failed to verify automation planning cursor target")?
    } else {
        false
    };
    let rotating = rows.len() > SCHEDULER_PASS_BATCH_LIMIT
        || (cursor_exists && rows.len() == SCHEDULER_PASS_BATCH_LIMIT);
    if !rotating && cursor_exists {
        rows = query_planning_rows(
            conn,
            &format!(
                "{PLANNING_ROW_SELECT}
                 WHERE definition.tombstoned_at IS NULL
                 ORDER BY definition.name ASC, definition.id ASC
                 LIMIT ?1"
            ),
            [i64::try_from(SCHEDULER_PASS_BATCH_LIMIT)
                .context("automation planning batch limit exceeds SQLite range")?],
        )?;
    } else {
        rows.truncate(SCHEDULER_PASS_BATCH_LIMIT);
    }
    Ok(PlanningDefinitionPage {
        rows,
        start_cursor: cursor,
        rotating,
    })
}

#[doc(hidden)]
pub fn advance_planning_cursor(
    conn: &Connection,
    page: &PlanningDefinitionPage,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<()> {
    let transaction = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)
        .context("failed to begin automation planning cursor transaction")?;
    let current_cursor = read_planning_cursor(&transaction)?;
    if current_cursor != page.start_cursor {
        transaction
            .commit()
            .context("failed to close stale automation planning cursor transaction")?;
        return Ok(());
    }
    let next = page.rotating.then(|| page.rows.last()).flatten();
    let next_revision = page
        .start_cursor
        .revision
        .checked_add(1)
        .context("automation planning cursor revision overflow")?;
    if let Some(fence) = scheduler_fence {
        let current: bool = transaction
            .query_row(
                "SELECT EXISTS(
                SELECT 1
                FROM automation_scheduler_authority
                WHERE id = 1 AND owner_id = ?1 AND generation = ?2
            )",
                params![fence.owner_id(), fence.generation()],
                |row| row.get(0),
            )
            .context("failed to verify scheduler authority for planning cursor")?;
        anyhow::ensure!(current, "automations scheduler fence is stale");
    }
    transaction
        .execute(
            "INSERT INTO automation_scheduler_planning_cursor
                (id, after_name, after_definition_id, revision)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                after_name = excluded.after_name,
                after_definition_id = excluded.after_definition_id,
                revision = excluded.revision",
            params![
                next.map(|row| row.name.as_str()),
                next.map(|row| row.id.as_str()),
                next_revision,
            ],
        )
        .map_err(|error| {
            anyhow::anyhow!("failed to advance automation planning cursor: {error}")
        })?;
    transaction
        .commit()
        .context("failed to commit automation planning cursor")?;
    Ok(())
}

#[doc(hidden)]
pub fn planning_cursor_definition_id(conn: &Connection) -> Result<Option<String>> {
    conn.query_row(
        "SELECT after_definition_id
         FROM automation_scheduler_planning_cursor
         WHERE id = 1",
        [],
        |row| row.get(0),
    )
    .optional()
    .map(Option::flatten)
    .context("failed to read automation planning cursor definition id")
}

#[doc(hidden)]
pub fn plan_bounded_definition_page(
    conn: &Connection,
    now: UtcTime,
    scheduler_fence: Option<&super::leadership::SchedulerFence>,
) -> Result<PlanningPass> {
    let page = planning_definition_page(conn)?;
    let mut report = PlanTickReport::default();
    let mut claimable_definition_ids = BTreeSet::new();
    for record in &page.rows {
        if record.status != ACTIVE_STATUS || record.quarantined {
            continue;
        }
        let definition = match stored_definition(&record.id, &record.definition_json) {
            Ok(definition) => definition,
            Err(error) => {
                report.failed.push(error);
                continue;
            }
        };
        if definition.status != RoutineStatus::Active || definition.declares_psyche_action() {
            continue;
        }
        let created_at = definition_created_at(conn, &definition.id).unwrap_or(now);
        match plan_latest_due_occurrence(conn, &definition, created_at, now) {
            Ok(PlanOutcome::Planned(occurrence)) => {
                claimable_definition_ids.insert(definition.id);
                report.planned.push(occurrence.id);
            }
            Ok(PlanOutcome::AlreadyFenced) => {
                claimable_definition_ids.insert(definition.id);
                report.already_fenced += 1;
            }
            Ok(PlanOutcome::NotDue) => {
                claimable_definition_ids.insert(definition.id);
            }
            Err(error) => report.failed.push(format!("{}: {error}", definition.id)),
        }
    }
    advance_planning_cursor(conn, &page, scheduler_fence)?;
    Ok(PlanningPass {
        report,
        claimable_definition_ids,
    })
}

#[doc(hidden)]
pub struct PlanningPass {
    #[doc(hidden)]
    pub report: PlanTickReport,
    #[doc(hidden)]
    pub claimable_definition_ids: BTreeSet<String>,
}

/// Reads the ACTIVE definitions from the store as validated records.
#[doc(hidden)]
pub fn active_definitions(conn: &Connection) -> Result<(Vec<RoutineDefinition>, Vec<String>)> {
    let records = super::store::list_definitions(conn)?;
    let quarantined: BTreeSet<String> = {
        let mut statement = conn
            .prepare(
                "SELECT automation_id
                 FROM main.automation_retry_state
                 WHERE quarantined_at IS NOT NULL",
            )
            .context("failed to prepare retry quarantine list")?;
        let rows = statement
            .query_map([], |row| row.get(0))
            .context("failed to list retry quarantines")?;
        rows.collect::<std::result::Result<_, _>>()
            .context("failed to read retry quarantine")?
    };
    let mut definitions = Vec::new();
    let mut failures = Vec::new();
    for record in records {
        if record.status != ACTIVE_STATUS {
            continue;
        }
        if quarantined.contains(&record.id) {
            continue;
        }
        let definition = match stored_definition(&record.id, &record.definition_json) {
            Ok(definition) => definition,
            Err(error) => {
                failures.push(error);
                continue;
            }
        };
        if definition.status != RoutineStatus::Active || definition.declares_psyche_action() {
            continue;
        }
        definitions.push(definition);
    }
    Ok((definitions, failures))
}

/// The revision metadata planning verifies before it fences a slot: an
/// `ACTIVE` row with a digest that matches its stored definition, which must
/// be `definition`, and a readable revision time. Returns the digest and that
/// time. The error can carry definition text, as `stored_definition`'s can.
#[doc(hidden)]
pub fn verified_revision(
    current: &super::store::RoutineRecord,
    definition: &RoutineDefinition,
) -> std::result::Result<(String, UtcTime), String> {
    let Some(current_digest) = current.definition_digest.clone() else {
        return Err(format!(
            "routine `{}` has unverifiable definition metadata",
            definition.id
        ));
    };
    let persisted_digest = super::contract::migration::definition_digest(&current.definition_json)
        .map_err(|error| {
            format!(
                "failed to digest stored routine `{}`: {error:#}",
                definition.id
            )
        })?;
    let persisted_definition: RoutineDefinition = serde_json::from_str(&current.definition_json)
        .map_err(|error| {
            format!(
                "stored routine `{}` is unreadable while planning: {error}",
                definition.id
            )
        })?;
    if current.status != ACTIVE_STATUS
        || persisted_digest != current_digest
        || persisted_definition != *definition
    {
        return Err(format!(
            "routine `{}` definition changed while planning",
            definition.id
        ));
    }
    let revision_updated_at =
        crate::timestamp::parse_rfc3339(&current.updated_at).map_err(|error| {
            format!(
                "routine `{}` has invalid revision updated_at: {error}",
                definition.id
            )
        })?;
    Ok((current_digest, revision_updated_at))
}

/// The stored `status` the scheduler plans from, compared byte for byte.
#[doc(hidden)]
pub const ACTIVE_STATUS: &str = "ACTIVE";

/// Parses and validates one stored definition as planning does. The error
/// names the routine and can carry definition text; keep it out of
/// diagnostics that leave the daemon.
#[doc(hidden)]
pub fn stored_definition(
    id: &str,
    definition_json: &str,
) -> std::result::Result<RoutineDefinition, String> {
    let definition: RoutineDefinition = serde_json::from_str(definition_json)
        .map_err(|error| format!("stored routine `{id}` is unreadable: {error}"))?;
    definition
        .validate()
        .map_err(|error| format!("stored routine `{id}` is invalid: {error}"))?;
    definition
        .validate_durable()
        .map_err(|error| format!("stored routine `{id}` is invalid: {error}"))?;
    Ok(definition)
}

#[doc(hidden)]
pub fn active_definition_ids(conn: &Connection) -> Result<BTreeSet<String>> {
    active_definitions(conn).map(|(definitions, _)| {
        definitions
            .into_iter()
            .map(|definition| definition.id)
            .collect()
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct EligibleOccurrence {
    pub id: String,
    pub automation_id: String,
    pub scheduled_for: String,
}

#[doc(hidden)]
pub fn eligible_occurrences(
    conn: &Connection,
    now: UtcTime,
    limit: usize,
) -> Result<Vec<EligibleOccurrence>> {
    let active_definition_ids = active_definition_ids(conn)?;
    eligible_occurrences_for_active_definition_ids(conn, now, limit, &active_definition_ids, None)
}

/// The eligible queue restricted to one automation. Eligibility is decided
/// by the same query the scheduler claims from; the restriction is applied
/// inside it, so the limit bounds the automation's rows, not a global page.
#[doc(hidden)]
pub fn eligible_occurrences_for_automation(
    conn: &Connection,
    now: UtcTime,
    limit: usize,
    automation_id: &str,
) -> Result<Vec<EligibleOccurrence>> {
    let active_definition_ids = active_definition_ids(conn)?;
    eligible_occurrences_for_active_definition_ids(
        conn,
        now,
        limit,
        &active_definition_ids,
        Some(automation_id),
    )
}

// Shared candidate relation: scheduler pages and doctor totals must apply
// identical latest-only, definition, retry, quarantine and overlap predicates.
// Direct candidate-query and transitive active-definition prerequisites.
// The doctor checks these before calling the canonical eligibility reader.
#[doc(hidden)]
pub const ELIGIBILITY_QUERY_PREREQUISITES: &[(&str, &[&str])] = &[
    (
        "automation_definitions",
        &[
            "id",
            "name",
            "status",
            "definition_json",
            "revision",
            "definition_digest",
            "lifecycle_state",
            "tombstoned_at",
            "updated_at",
        ],
    ),
    ("automation_missions", &["automation_id"]),
    (
        "automation_retry_state",
        &["automation_id", "quarantined_at"],
    ),
    (
        "automation_occurrences",
        &["id", "automation_id", "scheduled_for", "state"],
    ),
    (
        "automation_runs",
        &[
            "id",
            "automation_id",
            "occurrence_id",
            "status",
            "timeout_at",
        ],
    ),
    ("automation_attempts", &["run_id", "state", "not_before"]),
];

#[doc(hidden)]
pub const ELIGIBLE_OCCURRENCES_SQL: &str = "WITH active_definition(automation_id) AS (
                     SELECT value FROM json_each(?2)
                 )
                 SELECT occurrence.id,
                        occurrence.automation_id,
                        occurrence.scheduled_for
                 FROM main.automation_occurrences AS occurrence
                 WHERE occurrence.state = 'planned'
                   AND occurrence.scheduled_for <= ?1
                   AND occurrence.scheduled_for = (
                       SELECT MAX(candidate.scheduled_for)
                       FROM main.automation_occurrences AS candidate
                       WHERE candidate.automation_id = occurrence.automation_id
                         AND candidate.state = 'planned'
                         AND candidate.scheduled_for <= ?1
                         AND NOT EXISTS (
                             SELECT 1
                             FROM main.automation_runs AS active_run
                             WHERE active_run.automation_id = candidate.automation_id
                               AND active_run.status = 'running'
                               AND active_run.occurrence_id IS NOT candidate.id
                         )
                         AND NOT EXISTS (
                             SELECT 1
                             FROM main.automation_runs AS retry_run
                             JOIN main.automation_attempts AS retry_attempt
                               ON retry_attempt.run_id = retry_run.id
                             WHERE retry_run.occurrence_id = candidate.id
                               AND retry_run.status = 'running'
                               AND retry_attempt.state = 'adopted'
                               AND (
                                   retry_attempt.not_before > ?1
                                   OR retry_run.timeout_at <= ?1
                               )
                         )
                   )
                   AND (
                       occurrence.automation_id IN (
                           SELECT automation_id FROM active_definition
                       )
                       OR EXISTS (
                            SELECT 1
                            FROM main.automation_runs AS retry_run
                            JOIN main.automation_attempts AS retry_attempt
                              ON retry_attempt.run_id = retry_run.id
                            WHERE retry_run.occurrence_id = occurrence.id
                              AND retry_run.status = 'running'
                              AND retry_attempt.state = 'adopted'
                              AND retry_attempt.not_before <= ?1
                              AND (
                                  retry_run.timeout_at IS NULL
                                  OR retry_run.timeout_at > ?1
                              )
                        )
                   )
                   AND NOT EXISTS (
                       SELECT 1
                       FROM main.automation_retry_state
                       WHERE automation_id = occurrence.automation_id
                         AND quarantined_at IS NOT NULL
                   )
                   AND NOT EXISTS (
                       SELECT 1
                       FROM main.automation_occurrences AS active_occurrence
                       WHERE active_occurrence.automation_id = occurrence.automation_id
                         AND active_occurrence.state IN ('claimed', 'running')
                   )
                   AND NOT EXISTS (
                       SELECT 1
                       FROM main.automation_runs AS active_run
                       WHERE active_run.automation_id = occurrence.automation_id
                         AND active_run.status = 'running'
                         AND active_run.occurrence_id IS NOT occurrence.id
                   )
                   AND NOT EXISTS (
                       SELECT 1
                       FROM main.automation_runs AS retry_run
                       JOIN main.automation_attempts AS retry_attempt
                         ON retry_attempt.run_id = retry_run.id
                       WHERE retry_run.occurrence_id = occurrence.id
                         AND retry_run.status = 'running'
                         AND retry_attempt.state = 'adopted'
                         AND (
                             retry_attempt.not_before > ?1
                             OR retry_run.timeout_at <= ?1
                         )
                   )
                   AND (?3 IS NULL OR occurrence.automation_id = ?3)";

/// A closed classification for selected queue metadata; no persisted text is retained.
#[derive(Debug)]
#[doc(hidden)]
pub struct InvalidEligibleTimestamp;

impl std::fmt::Display for InvalidEligibleTimestamp {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid eligible occurrence timestamp")
    }
}

impl std::error::Error for InvalidEligibleTimestamp {}

/// A closed diagnostic classification; loader reasons and IDs never cross this boundary.
#[derive(Debug)]
#[doc(hidden)]
pub struct InvalidEligibleDefinition;

impl std::fmt::Display for InvalidEligibleDefinition {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("invalid eligible automation definition")
    }
}

impl std::error::Error for InvalidEligibleDefinition {}

/// The caller owns the read snapshot spanning definition validation and this count.
#[doc(hidden)]
pub fn eligible_occurrence_count(conn: &Connection, now: UtcTime) -> Result<u64> {
    let (definitions, failures) = active_definitions(conn)?;
    // Scheduler claiming may skip invalid definitions. A diagnostic count must
    // not turn those failures into apparently complete empty/partial evidence.
    if !failures.is_empty() {
        return Err(InvalidEligibleDefinition.into());
    }
    let active_definition_ids = definitions
        .into_iter()
        .map(|definition| definition.id)
        .collect::<BTreeSet<_>>();
    let active_definition_ids_json = serde_json::to_string(&active_definition_ids)
        .context("failed to encode validated automation definition ids")?;
    // Stream only bounded timestamps, rather than materializing IDs, prompts
    // or the complete queue. The scheduler also validates selected timestamps;
    // COUNT(*) alone would silently count malformed persisted candidates.
    let mut statement = conn
        .prepare(&format!(
            "SELECT substr(CAST(scheduled_for AS BLOB), 1, 65) FROM ({ELIGIBLE_OCCURRENCES_SQL})"
        ))
        .context("failed to prepare eligible automation count")?;
    let mut rows = statement
        .query(params![iso(now), active_definition_ids_json, None::<&str>])
        .context("failed to query eligible automation count")?;
    let mut count = 0_u64;
    while let Some(row) = rows
        .next()
        .context("failed to read eligible automation count")?
    {
        let timestamp: Vec<u8> = row
            .get(0)
            .context("invalid eligible occurrence timestamp")?;
        if timestamp.len() > 64 {
            return Err(InvalidEligibleTimestamp.into());
        }
        let timestamp = std::str::from_utf8(&timestamp).map_err(|_| InvalidEligibleTimestamp)?;
        crate::timestamp::parse_rfc3339(timestamp).map_err(|_| InvalidEligibleTimestamp)?;
        count = count
            .checked_add(1)
            .context("eligible automation count overflow")?;
    }
    Ok(count)
}

#[doc(hidden)]
pub fn eligible_occurrences_for_active_definition_ids(
    conn: &Connection,
    now: UtcTime,
    limit: usize,
    active_definition_ids: &BTreeSet<String>,
    automation_id: Option<&str>,
) -> Result<Vec<EligibleOccurrence>> {
    anyhow::ensure!(
        (1..=100).contains(&limit),
        "eligible occurrence limit must be between 1 and 100"
    );
    let now_iso = iso(now);
    let active_definition_ids_json = serde_json::to_string(&active_definition_ids)
        .context("failed to encode validated automation definition ids")?;
    let bounded = i64::try_from(limit).context("eligible occurrence limit exceeds SQLite range")?;
    let candidates: Vec<(String, String, String)> = {
        let mut statement = conn
            .prepare(
                &format!(
                    "{ELIGIBLE_OCCURRENCES_SQL} ORDER BY occurrence.scheduled_for ASC, occurrence.id ASC LIMIT ?4"
                ),
            )
            .context("failed to prepare automations eligible queue query")?;
        let rows = statement
            .query_map(
                params![now_iso, active_definition_ids_json, automation_id, bounded],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .context("failed to query automations eligible queue")?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read automations eligible queue")?
    };

    candidates
        .into_iter()
        .map(|(id, automation_id, scheduled_for)| {
            crate::timestamp::parse_rfc3339(&scheduled_for).with_context(|| {
                format!("invalid scheduled occurrence timestamp `{scheduled_for}`")
            })?;
            Ok(EligibleOccurrence {
                id,
                automation_id,
                scheduled_for,
            })
        })
        .collect()
}

#[doc(hidden)]
pub fn definition_created_at(conn: &Connection, id: &str) -> Result<UtcTime> {
    let created: String = conn
        .query_row(
            "SELECT created_at FROM automation_definitions WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .with_context(|| format!("routine `{id}` has no definition row"))?;
    crate::timestamp::parse_rfc3339(&created)
        .context("routine created_at is not a valid RFC3339 timestamp")
}

/// Latest due slot for `definition` at or before `now`, walking forward from
/// `cursor` (never further back than the routine's creation time). Returns
/// `None` when the next slot is still in the future.
#[doc(hidden)]
pub fn latest_due_slot_after(
    definition: &RoutineDefinition,
    cursor: UtcTime,
    now: UtcTime,
) -> Result<Option<UtcTime>, String> {
    // A weekly local-time slot can be skipped by a DST gap, making the next
    // valid occurrence two weeks later. Starting just beyond that maximum
    // gap finds the latest slot without replaying the entire downtime.
    let mut walk = cursor.max(now - jiff::SignedDuration::from_hours(15 * 24));
    let mut latest: Option<UtcTime> = None;

    while let Some(next) = next_due(&definition.rrule, &definition.timezone, walk)? {
        if next <= walk {
            return Err("schedule did not advance while finding the latest due slot".to_string());
        }
        if next > now {
            break;
        }
        latest = Some(next);
        walk = next;
    }

    Ok(latest)
}

/// The instant a planning pass walks forward from: the time the current
/// revision took effect, advanced to the latest slot that revision has already
/// scheduled. Slots at or before it are never planned again.
#[doc(hidden)]
pub fn planning_cursor(
    revision_effective_at: UtcTime,
    latest_scheduled: Option<UtcTime>,
) -> UtcTime {
    latest_scheduled.map_or(revision_effective_at, |latest| {
        revision_effective_at.max(latest)
    })
}

/// The id that fences one schedule slot. Planning creates at most one
/// occurrence under it, whatever revision is current.
#[doc(hidden)]
pub fn scheduled_occurrence_id(automation_id: &str, slot: UtcTime) -> String {
    format!("{automation_id}-{}", slot.timestamp_millis())
}

#[doc(hidden)]
pub fn latest_scheduled_slot(
    conn: &Connection,
    automation_id: &str,
    automation_revision: u64,
    definition_digest: &str,
) -> Result<Option<UtcTime>, String> {
    let latest: Option<String> = conn
        .query_row(
            "SELECT MAX(scheduled_for)
             FROM main.automation_occurrences
             WHERE automation_id = ?1
               AND automation_revision = ?2
               AND definition_digest = ?3
               AND kind = 'scheduled'",
            params![
                automation_id,
                i64::try_from(automation_revision)
                    .map_err(|_| "definition revision exceeds SQLite range")?,
                definition_digest,
            ],
            |row| row.get(0),
        )
        .map_err(|error| format!("failed to read latest scheduled occurrence: {error}"))?;
    latest
        .map(|timestamp| {
            crate::timestamp::parse_rfc3339(&timestamp)
                .map_err(|error| {
                    format!(
                        "routine `{automation_id}` has an invalid scheduled occurrence timestamp: {error}"
                    )
                })
        })
        .transpose()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanOutcome {
    Planned(PlannedOccurrence),
    NotDue,
    AlreadyFenced,
}

/// Fences the latest due slot for one routine.
///
/// The bounded walk starts at the definition's creation time. Stored
/// occurrences are only idempotency fences; manual-run timestamps never
/// advance the schedule cursor.
pub fn plan_latest_due_occurrence(
    conn: &Connection,
    definition: &RoutineDefinition,
    created_at: UtcTime,
    now: UtcTime,
) -> Result<PlanOutcome, String> {
    let owns_transaction = conn.is_autocommit();
    if owns_transaction {
        conn.execute_batch("BEGIN IMMEDIATE")
            .map_err(|error| format!("failed to begin occurrence planning transaction: {error}"))?;
    } else {
        conn.execute_batch("SAVEPOINT coven_automation_occurrence_planning")
            .map_err(|error| format!("failed to create occurrence planning savepoint: {error}"))?;
    }

    let result = plan_latest_due_occurrence_in_transaction(conn, definition, created_at, now);
    match result {
        Ok(outcome) => {
            let committed = if owns_transaction {
                conn.execute_batch("COMMIT")
                    .map_err(|error| format!("failed to commit occurrence planning: {error}"))
            } else {
                conn.execute_batch("RELEASE SAVEPOINT coven_automation_occurrence_planning")
                    .map_err(|error| {
                        format!("failed to release occurrence planning savepoint: {error}")
                    })
            };
            if let Err(error) = committed {
                if owns_transaction {
                    let _ = conn.execute_batch("ROLLBACK");
                } else {
                    let _ = conn.execute_batch(
                        "ROLLBACK TO SAVEPOINT coven_automation_occurrence_planning;
                         RELEASE SAVEPOINT coven_automation_occurrence_planning;",
                    );
                }
                return Err(error);
            }
            Ok(outcome)
        }
        Err(error) => {
            if owns_transaction {
                let _ = conn.execute_batch("ROLLBACK");
            } else {
                let _ = conn.execute_batch(
                    "ROLLBACK TO SAVEPOINT coven_automation_occurrence_planning;
                     RELEASE SAVEPOINT coven_automation_occurrence_planning;",
                );
            }
            Err(error)
        }
    }
}

#[doc(hidden)]
pub fn plan_latest_due_occurrence_in_transaction(
    conn: &Connection,
    definition: &RoutineDefinition,
    created_at: UtcTime,
    now: UtcTime,
) -> Result<PlanOutcome, String> {
    if definition.status != RoutineStatus::Active || definition.declares_psyche_action() {
        return Ok(PlanOutcome::NotDue);
    }
    let current = super::store::get_definition(conn, &definition.id)
        .map_err(|error| format!("failed to load routine `{}`: {error:#}", definition.id))?
        .ok_or_else(|| format!("routine `{}` vanished while planning", definition.id))?;
    let (current_digest, revision_updated_at) = verified_revision(&current, definition)?;
    let revision_effective_at = created_at.max(revision_updated_at);
    let latest_scheduled =
        latest_scheduled_slot(conn, &definition.id, current.revision, &current_digest)?;
    let cursor = planning_cursor(revision_effective_at, latest_scheduled);
    let Some(slot) = latest_due_slot_after(definition, cursor, now)? else {
        return Ok(if latest_scheduled.is_some_and(|latest| latest <= now) {
            PlanOutcome::AlreadyFenced
        } else {
            PlanOutcome::NotDue
        });
    };

    let slot_iso = iso(slot);
    let now_iso = iso(now);
    let id = scheduled_occurrence_id(&definition.id, slot);
    let changed = conn
        .execute(
            "INSERT OR IGNORE INTO automation_occurrences
                (id, automation_id, automation_revision, definition_digest, scheduled_for, kind,
                 state, attempt, created_at, updated_at)
             SELECT ?1, ?2, definition.revision, definition.definition_digest, ?3,
                    'scheduled', 'planned', 0, ?4, ?4
             FROM automation_definitions AS definition
             WHERE definition.id = ?2
               AND definition.revision = ?5
               AND definition.definition_digest = ?6
               AND definition.status = 'ACTIVE'
               AND definition.tombstoned_at IS NULL
               AND definition.definition_digest IS NOT NULL",
            params![
                id,
                definition.id,
                slot_iso,
                now_iso,
                i64::try_from(current.revision)
                    .map_err(|_| "definition revision exceeds SQLite range")?,
                current_digest,
            ],
        )
        .map_err(|error| format!("failed to fence occurrence: {error}"))?;

    if changed == 0 {
        let already_fenced: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM automation_occurrences WHERE id = ?1)",
                [&id],
                |row| row.get(0),
            )
            .map_err(|error| format!("failed to inspect occurrence fence: {error}"))?;
        return if already_fenced {
            Ok(PlanOutcome::AlreadyFenced)
        } else {
            Err(format!(
                "routine `{}` definition changed while planning",
                definition.id
            ))
        };
    }

    Ok(PlanOutcome::Planned(PlannedOccurrence {
        id,
        automation_id: definition.id.clone(),
        scheduled_for: slot_iso,
        state: "planned".to_string(),
    }))
}

/// One bounded planning tick over the durable rotating definition page.
/// Repeated pages are idempotent because each schedule slot has a unique
/// occurrence fence. Production ticks go through `tick`, which adds lease
/// recovery and claiming; this stays public for planning-only callers and
/// tests.
pub fn tick_planning(conn: &Connection, now: UtcTime) -> Result<PlanTickReport> {
    let mut report = plan_bounded_definition_page(conn, now, None)?.report;

    // Count paused routines for observability.
    let paused: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM automation_definitions WHERE status = 'PAUSED'",
            [],
            |row| row.get(0),
        )
        .context("failed to count paused routines")?;
    report.paused_skipped = paused as usize;

    Ok(report)
}
