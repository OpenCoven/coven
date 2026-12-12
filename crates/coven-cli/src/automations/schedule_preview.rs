//! `coven.automations.schedule.preview.v1`: the slots the planner would
//! consider for one routine, or for every routine, inside a bounded window
//! (coven#1908).
//!
//! The answer is computed with the planner's own functions: the cursor from
//! [`planning_cursor`], slots from [`next_due`] and the latest-only choice
//! from [`latest_due_slot_after`], and fences by [`scheduled_occurrence_id`].
//! It models one planning pass at `observedAt`, none between the daemon's
//! clock and `observedAt`, and a pass at every slot after it. It reads one
//! snapshot and writes nothing. Only ids, times, revisions and enumerated
//! codes leave; prompts, digests and failure text stay in the store.

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::definition::{RoutineDefinition, RoutineStatus, RoutineTimezone};
use super::occurrences::{
    latest_due_slot_after, latest_scheduled_slot, planning_cursor, scheduled_occurrence_id,
    stored_definition, verified_revision, ACTIVE_STATUS,
};
use super::schedule::next_due;
use super::store::RoutineRecord;
use crate::timestamp::Rfc3339;

pub(crate) const ACTION: &str = "coven.automations.schedule.preview.v1";

/// The planner never walks further than this to find a slot, so a longer
/// window would describe slots no single search reaches.
pub(crate) const MAX_WINDOW_DAYS: i64 = 15;
pub(crate) const DEFAULT_LIMIT: usize = 100;
pub(crate) const MAX_LIMIT: usize = 500;
const MAX_ID_LEN: usize = 512;

/// The wire request. Unknown fields are refused.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct WireRequest {
    #[allow(dead_code)]
    action: String,
    from: String,
    to: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    observed_at: Option<String>,
    #[serde(default)]
    limit: Option<u64>,
    // Envelope fields every control action may carry.
    #[serde(default)]
    #[allow(dead_code)]
    origin: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    intent_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreviewRequest {
    pub(crate) id: Option<String>,
    pub(crate) from: DateTime<Utc>,
    pub(crate) to: DateTime<Utc>,
    pub(crate) observed_at: DateTime<Utc>,
    pub(crate) limit: usize,
}

/// Validates a request against the daemon's clock. Every reason is fixed
/// text that names a field, never an input value.
pub(crate) fn parse_request(payload: &Value, now: DateTime<Utc>) -> Result<PreviewRequest, String> {
    let wire: WireRequest = serde_json::from_value(payload.clone()).map_err(|_| {
        "schedule preview requires `from` and `to` and accepts only `id`, `observedAt` \
         and `limit`"
            .to_owned()
    })?;
    let from = parse_time(&wire.from, "from")?;
    let to = parse_time(&wire.to, "to")?;
    if to <= from {
        return Err("`to` must be after `from`".to_owned());
    }
    if to - from > Duration::days(MAX_WINDOW_DAYS) {
        return Err(format!(
            "the window may span at most {MAX_WINDOW_DAYS} days, the planner's search window"
        ));
    }
    let observed_at = match wire.observed_at {
        Some(observed_at) => {
            let observed_at = parse_time(&observed_at, "observedAt")?;
            if observed_at < now {
                return Err(
                    "`observedAt` may not be earlier than the daemon's clock: stored fences \
                     describe the present"
                        .to_owned(),
                );
            }
            observed_at
        }
        None => now,
    };
    let limit = match wire.limit {
        None => DEFAULT_LIMIT,
        Some(limit) if (1..=MAX_LIMIT as u64).contains(&limit) => limit as usize,
        Some(_) => return Err(format!("`limit` must be between 1 and {MAX_LIMIT}")),
    };
    if let Some(id) = &wire.id {
        if !valid_id(id) {
            return Err("`id` is not a valid automation id".to_owned());
        }
    }
    Ok(PreviewRequest {
        id: wire.id,
        from,
        to,
        observed_at,
        limit,
    })
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && !id.chars().any(char::is_control) && id.trim() == id
}

fn parse_time(value: &str, field: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|instant| instant.with_timezone(&Utc))
        .map_err(|_| format!("`{field}` must be an RFC 3339 timestamp"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Disposition {
    WouldPlan,
    AlreadyPlanned,
    MisfireLatestOnly,
    SkippedNotActive,
    SkippedQuarantined,
    SkippedDefinitionUnavailable,
    SkippedNotScheduled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Row {
    pub(crate) automation_id: String,
    pub(crate) revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) slot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) local_slot: Option<String>,
    pub(crate) disposition: Disposition,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) occurrence_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) occurrence_revision: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    pub(crate) observed_at: String,
    pub(crate) from: String,
    pub(crate) to: String,
    pub(crate) rows: Vec<Row>,
    pub(crate) truncated: bool,
}

pub(crate) enum Lookup {
    Found(Preview),
    NotFound,
    Tombstoned,
}

/// Definition, quarantine and creation time in one statement, so they come
/// from one snapshot. Missions are not scheduled routines and are absent, as
/// in `explain`.
const ROUTINE_SELECT: &str = "
    SELECT definition.id, definition.name, definition.status, definition.definition_json,
           definition.revision, definition.definition_digest, definition.lifecycle_state,
           definition.tombstoned_at, definition.updated_at,
           EXISTS (SELECT 1 FROM main.automation_retry_state AS retry_state
                   WHERE retry_state.automation_id = definition.id
                     AND retry_state.quarantined_at IS NOT NULL),
           definition.created_at
    FROM main.automation_definitions AS definition
    WHERE NOT EXISTS (
          SELECT 1 FROM main.automation_missions AS mission
          WHERE mission.automation_id = definition.id
      )";

type RoutineRow = (RoutineRecord, bool, String);

fn routine_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RoutineRow> {
    Ok((
        super::store::routine_record_from_row(row)?,
        row.get::<_, bool>(9)?,
        row.get::<_, String>(10)?,
    ))
}

/// Previews `request` against the store at `now`, the daemon's clock.
pub(crate) fn preview(
    conn: &Connection,
    request: &PreviewRequest,
    now: DateTime<Utc>,
) -> Result<Lookup> {
    // A deferred transaction: every read below comes from one snapshot, and
    // dropping it writes nothing.
    let snapshot = conn
        .unchecked_transaction()
        .context("failed to begin the schedule preview read")?;
    let conn: &Connection = &snapshot;
    let observed_at = request.observed_at.max(now);

    let routines: Vec<RoutineRow> = match &request.id {
        Some(id) => {
            let row = conn
                .query_row(
                    &format!("{ROUTINE_SELECT} AND definition.id = ?1"),
                    [id],
                    routine_row,
                )
                .optional()
                .context("failed to read the routine to preview")?;
            match row {
                None => return Ok(Lookup::NotFound),
                Some((record, ..)) if record.tombstoned_at.is_some() => {
                    return Ok(Lookup::Tombstoned)
                }
                Some(row) => vec![row],
            }
        }
        None => {
            let mut statement = conn
                .prepare(&format!(
                    "{ROUTINE_SELECT} AND definition.tombstoned_at IS NULL ORDER BY definition.id"
                ))
                .context("failed to read the routines to preview")?;
            let rows = statement
                .query_map([], routine_row)
                .context("failed to read the routines to preview")?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .context("failed to read the routines to preview")?
        }
    };

    let mut rows = Vec::new();
    let mut truncated = false;
    for (record, quarantined, created_at) in &routines {
        let routine_rows = routine_rows(
            conn,
            record,
            *quarantined,
            created_at,
            request,
            observed_at,
            request.limit + 1 - rows.len(),
        )?;
        rows.extend(routine_rows);
        if rows.len() > request.limit {
            rows.truncate(request.limit);
            truncated = true;
            break;
        }
    }

    // Keep the existing millisecond spelling when exact. The CLI compares
    // instants, so rounding either bound can invalidate even an empty preview.
    let preview_time = |instant: DateTime<Utc>| {
        if instant.timestamp_subsec_nanos().is_multiple_of(1_000_000) {
            instant.millis_z()
        } else {
            instant.auto_z()
        }
    };
    Ok(Lookup::Found(Preview {
        observed_at: preview_time(observed_at),
        from: preview_time(request.from),
        to: preview_time(request.to),
        rows,
        truncated,
    }))
}

/// The rows for one routine, at most `budget` of them, in slot order.
fn routine_rows(
    conn: &Connection,
    record: &RoutineRecord,
    quarantined: bool,
    created_at: &str,
    request: &PreviewRequest,
    observed_at: DateTime<Utc>,
    budget: usize,
) -> Result<Vec<Row>> {
    let skip = |disposition| -> Result<Vec<Row>> {
        Ok(vec![Row {
            automation_id: record.id.clone(),
            revision: record.revision,
            slot: None,
            local_slot: None,
            disposition,
            occurrence_id: None,
            occurrence_revision: None,
        }])
    };
    // The planning pass's own order: stored status and quarantine, then the
    // definition, then the definition's own status and action, then the
    // revision it verifies before it fences a slot.
    if record.status != ACTIVE_STATUS {
        return skip(Disposition::SkippedNotActive);
    }
    if quarantined {
        return skip(Disposition::SkippedQuarantined);
    }
    let Ok(definition) = stored_definition(&record.id, &record.definition_json) else {
        return skip(Disposition::SkippedDefinitionUnavailable);
    };
    if definition.status != RoutineStatus::Active {
        return skip(Disposition::SkippedNotActive);
    }
    if definition.declares_psyche_action() {
        return skip(Disposition::SkippedNotScheduled);
    }
    let planning = (definition.id == record.id)
        .then(|| verified_revision(record, &definition).ok())
        .flatten()
        .zip(
            DateTime::parse_from_rfc3339(created_at)
                .ok()
                .map(|created| created.with_timezone(&Utc)),
        );
    let Some(((digest, revision_updated_at), created)) = planning else {
        return skip(Disposition::SkippedDefinitionUnavailable);
    };
    let Ok(latest) = latest_scheduled_slot(conn, &record.id, record.revision, &digest) else {
        return skip(Disposition::SkippedDefinitionUnavailable);
    };
    let cursor = planning_cursor(created.max(revision_updated_at), latest);
    let Ok(late) = latest_due_slot_after(&definition, cursor, observed_at) else {
        return skip(Disposition::SkippedDefinitionUnavailable);
    };

    let mut fence = conn
        .prepare_cached("SELECT automation_revision FROM main.automation_occurrences WHERE id = ?1")
        .context("failed to read the routine's planned slots")?;
    let mut rows = Vec::new();
    // `next_due` returns the first slot strictly after its cursor, so start
    // one millisecond early to include a slot at `from`.
    let mut walk = request.from - Duration::milliseconds(1);
    while rows.len() < budget {
        let Ok(next) = next_due(&definition.rrule, definition.timezone, walk) else {
            return skip(Disposition::SkippedDefinitionUnavailable);
        };
        let Some(slot) = next.filter(|slot| *slot < request.to) else {
            break;
        };
        walk = slot;
        // The initial millisecond of lookback can also include an earlier slot.
        if slot < request.from {
            continue;
        }
        let occurrence_id = scheduled_occurrence_id(&record.id, slot);
        let fenced: Option<i64> = fence
            .query_row([&occurrence_id], |row| row.get(0))
            .optional()
            .context("failed to read the routine's planned slots")?;
        let disposition = match fenced {
            Some(_) => Disposition::AlreadyPlanned,
            // No pass considers a slot at or before the cursor again.
            None if slot <= cursor => continue,
            None if slot > observed_at || late == Some(slot) => Disposition::WouldPlan,
            None => Disposition::MisfireLatestOnly,
        };
        rows.push(Row {
            automation_id: record.id.clone(),
            revision: record.revision,
            slot: Some(slot.millis_z()),
            local_slot: Some(local_slot(&definition, slot)),
            disposition,
            occurrence_revision: fenced.and_then(|revision| u64::try_from(revision).ok()),
            occurrence_id: fenced.map(|_| occurrence_id),
        });
    }
    Ok(rows)
}

/// The slot as wall-clock time in the routine's timezone, with its offset.
fn local_slot(definition: &RoutineDefinition, slot: DateTime<Utc>) -> String {
    const FORMAT: &str = "%Y-%m-%dT%H:%M:%S%:z";
    match definition.timezone {
        RoutineTimezone::Iana(timezone) => slot.with_timezone(&timezone).format(FORMAT),
        RoutineTimezone::Utc | RoutineTimezone::Local => slot.format(FORMAT),
    }
    .to_string()
}

#[cfg(test)]
#[path = "schedule_preview_tests.rs"]
mod tests;
