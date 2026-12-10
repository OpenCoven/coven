//! `run.reconcile.preview.v1` (#1909): for one run, what
//! `occurrence.recover.v1` would decide now, and which stored evidence that
//! rests on, without deciding anything.

use chrono::{DateTime, Utc};
use rusqlite::Connection;
use serde_json::Value;

#[cfg(test)]
use crate::timestamp::Rfc3339;

pub(crate) const ACTION: &str = "coven.automations.run.reconcile.preview.v1";

/// The preview of one run, or that no run has the id.
#[derive(Debug)]
pub(crate) enum Lookup {
    Found(Value),
    NotFound,
}

/// Previews `run_id` at `now`.
pub(crate) fn preview(
    _conn: &Connection,
    _run_id: &str,
    _now: DateTime<Utc>,
) -> Result<Lookup, String> {
    Ok(Lookup::NotFound)
}

/// Previews `run_id` at `now` with `verifier`.
#[cfg(test)]
pub(crate) fn preview_with(
    _conn: &Connection,
    _run_id: &str,
    _verifier: &dyn super::contract::runtime_terminal_evidence::RuntimeTerminalEvidenceVerifier,
    _now: DateTime<Utc>,
) -> Result<Lookup, String> {
    Ok(Lookup::NotFound)
}

#[cfg(test)]
#[path = "reconcile_preview_tests.rs"]
mod tests;
