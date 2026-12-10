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

#![allow(dead_code)] // Red stub: the tests land before the implementation.

use anyhow::Result;
use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
pub(crate) fn parse_request(
    _payload: &Value,
    _now: DateTime<Utc>,
) -> Result<PreviewRequest, String> {
    Err("schedule preview is not implemented yet".to_owned())
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= MAX_ID_LEN && !id.chars().any(char::is_control) && id.trim() == id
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

/// Previews `request` against the store at `now`, the daemon's clock.
pub(crate) fn preview(
    _conn: &Connection,
    request: &PreviewRequest,
    now: DateTime<Utc>,
) -> Result<Lookup> {
    Ok(Lookup::Found(Preview {
        observed_at: now.millis_z(),
        from: request.from.millis_z(),
        to: request.to.millis_z(),
        rows: Vec::new(),
        truncated: false,
    }))
}

#[cfg(test)]
#[path = "schedule_preview_tests.rs"]
mod tests;
