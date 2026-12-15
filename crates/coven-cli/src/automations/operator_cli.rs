//! Owner-local, read-only operator views over the daemon's control actions.
//! Keep diagnostics separate from raw run records, which can contain logs.

#[cfg(test)]
use crate::timestamp::UtcTime;
use anyhow::{anyhow, bail, Result};
use coven_client::{DaemonClient, DaemonEndpoint};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug)]
pub(crate) enum View<'a> {
    Status,
    Occurrence(&'a str),
    Run(&'a str),
    Attempts(&'a str),
    Explain(&'a str),
    Reconcile(&'a str),
}

impl View<'_> {
    fn action(self) -> &'static str {
        match self {
            Self::Status => "coven.automations.scheduler.status.v1",
            Self::Occurrence(_) => "coven.automations.occurrence.get.v1",
            Self::Run(_) | Self::Attempts(_) => "coven.automations.run.get.v1",
            Self::Explain(_) => super::explain::ACTION,
            Self::Reconcile(_) => super::reconcile_preview::ACTION,
        }
    }

    fn request(self) -> Result<Value> {
        let mut request = json!({"action": self.action()});
        if let Self::Occurrence(id)
        | Self::Run(id)
        | Self::Attempts(id)
        | Self::Explain(id)
        | Self::Reconcile(id) = self
        {
            if id.is_empty()
                || id.len() > 512
                || id.chars().any(char::is_control)
                || id.trim() != id
            {
                bail!("automation inspection id is invalid");
            }
            let field = if matches!(self, Self::Reconcile(_)) {
                "runId"
            } else {
                "id"
            };
            request[field] = json!(id);
        }
        Ok(request)
    }
}

pub(crate) fn run(view: View<'_>, as_json: bool) -> Result<()> {
    let request = view.request()?;
    let home = crate::paths::coven_home_dir()
        .map_err(|_| anyhow!("cannot resolve Coven home for automation inspection"))?;
    let endpoint = DaemonEndpoint::discover(home).map_err(|_| {
        anyhow!("owner-local Coven daemon unavailable; check `coven daemon status`")
    })?;
    if !endpoint.is_owner_local() {
        bail!("automation inspection requires owner-local daemon IPC");
    }
    let response = DaemonClient::new(endpoint)
        .request_json("POST", "/api/v1/actions", Some(&request))
        .map_err(|_| anyhow!("automation inspection could not reach a compatible owner-local daemon; check `coven daemon status`"))?;
    // Never propagate daemon error text: it can include database paths or logs.
    if response.status != 200 {
        if let Some(message) = known_refusal(view, response.status, &response.body) {
            bail!(message);
        }
        bail!(
            "automation inspection was refused by the daemon (HTTP {})",
            response.status
        );
    }
    let response: Value = serde_json::from_slice(&response.body)
        .map_err(|_| anyhow!("automation inspection response is invalid"))?;
    let output = project(view, &response)?;
    if !as_json {
        println!("Automations inspection (owner-local, read-only)");
    }
    // JSON escaping also prevents persisted ids from injecting terminal controls.
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// Previews what `occurrence.recover.v1` would decide for `run_id`. Only the
/// preview exists, so the command is refused without `--dry-run`, before any
/// daemon or store is touched.
pub(crate) fn reconcile(run_id: &str, dry_run: bool, as_json: bool) -> Result<()> {
    if !dry_run {
        bail!(RECONCILE_NEEDS_DRY_RUN);
    }
    run(View::Reconcile(run_id), as_json)
}

const RECONCILE_NEEDS_DRY_RUN: &str = "`coven automations reconcile` only previews; pass \
     --dry-run. Recovery itself is the owner's `occurrence.recover.v1` determination";

/// A typed refusal an operator can act on, recognized by status, code and
/// action together. Its message is still never shown.
fn known_refusal(view: View<'_>, status: u16, body: &[u8]) -> Option<&'static str> {
    if !matches!(view, View::Explain(_) | View::Reconcile(_)) {
        return None;
    }
    let body: Value = serde_json::from_slice(body).ok()?;
    if body["action"] != view.action() {
        return None;
    }
    if let View::Reconcile(_) = view {
        // A daemon from before the preview answers it as an unknown action,
        // untyped.
        if status == 400
            && body["error"].is_null()
            && body["reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("unknown action"))
        {
            return Some("this Coven daemon does not offer reconcile previews; upgrade it");
        }
        return match (status, body["error"]["code"].as_str()?) {
            (404, "NOT_FOUND") => Some("automation run was not found"),
            (403, "AUTHORITY_REQUIRED") => {
                Some("reconcile previews require the owner's local daemon connection")
            }
            _ => None,
        };
    }
    match (status, body["error"]["code"].as_str()?) {
        (404, "NOT_FOUND") => Some("automation routine was not found"),
        (410, "GONE_TOMBSTONED") => Some("automation routine is tombstoned"),
        _ => None,
    }
}

fn project(view: View<'_>, response: &Value) -> Result<Value> {
    let invalid = || anyhow!("automation inspection response is invalid");
    if response["ok"] != true
        || response["accepted"] != true
        || response["status"] != "completed"
        || response["action"] != view.action()
        || response["event"]["action"] != view.action()
    {
        return Err(invalid());
    }
    let payload = &response["event"]["payload"];
    let mut output = json!({"schemaVersion": "coven.automations.inspection.v1"});
    match view {
        View::Status => {
            let status: Scheduler =
                serde_json::from_value(payload["scheduler"].clone()).map_err(|_| invalid())?;
            output["scheduler"] = serde_json::to_value(status)?;
        }
        View::Occurrence(id) => {
            if payload.get("occurrence") == Some(&Value::Null) {
                bail!("automation occurrence was not found");
            }
            let occurrence: Occurrence =
                serde_json::from_value(payload["occurrence"].clone()).map_err(|_| invalid())?;
            if occurrence.id != id {
                return Err(invalid());
            }
            output["occurrence"] = serde_json::to_value(occurrence)?;
        }
        View::Run(id) | View::Attempts(id) => {
            if payload.get("run") == Some(&Value::Null) {
                bail!("automation run was not found");
            }
            let run: Run = serde_json::from_value(payload["run"].clone()).map_err(|_| invalid())?;
            if run.id != id {
                return Err(invalid());
            }
            if matches!(view, View::Attempts(_)) {
                output["runId"] = json!(run.id);
                output["attempts"] = serde_json::to_value(run.attempts)?;
            } else {
                output["run"] = serde_json::to_value(run)?;
            }
        }
        View::Explain(id) => {
            let explanation: Explanation =
                serde_json::from_value(payload["explanation"].clone()).map_err(|_| invalid())?;
            if explanation.automation_id != id
                || explanation.conditions.is_empty()
                || explanation.work.is_some() != explanation.work_truncated.is_some()
            {
                return Err(invalid());
            }
            output["explanation"] = serde_json::to_value(explanation)?;
        }
        View::Reconcile(id) => {
            let preview: ReconcilePreview =
                serde_json::from_value(payload["reconcile"].clone()).map_err(|_| invalid())?;
            if preview.run_id != id
                || (preview.held != preview.external_effect.is_some())
                || (!preview.held && !preview.findings.is_empty())
                || preview.determinations.iter().any(|entry| {
                    entry.accepted != entry.resulting_state.is_some()
                        || entry.accepted == entry.refusal_code.is_some()
                })
            {
                return Err(invalid());
            }
            output["reconcile"] = serde_json::to_value(preview)?;
        }
    }
    Ok(output)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconcilePreview {
    run_id: String,
    occurrence_id: Option<String>,
    automation_id: String,
    observed_at: String,
    run_status: String,
    occurrence_state: Option<String>,
    attempt: Option<ReconcileAttempt>,
    session_status: Option<String>,
    held: bool,
    external_effect: Option<String>,
    findings: Vec<String>,
    determinations: Vec<ReconcileDetermination>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconcileAttempt {
    number: i64,
    state: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReconcileDetermination {
    determination: String,
    accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resulting_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal_code: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Scheduler {
    authority_assigned: bool,
    generation: i64,
    owner_id: Option<String>,
    acquired_at: Option<String>,
    last_pass: Option<Pass>,
    queue: Queue,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pass {
    generation: i64,
    trigger: String,
    scheduled_at: String,
    started_at: String,
    start_lag_ms: i64,
    finished_at: String,
    duration_ms: i64,
    status: String,
    error_class: Option<String>,
    planned: Option<i64>,
    recovered: Option<i64>,
    claimed: Option<i64>,
    dispatched: Option<i64>,
    failures: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Queue {
    planned: i64,
    claimed: i64,
    running: i64,
    recovery_required: i64,
    batch_limit: usize,
    planning_batch_limit: usize,
    oldest_eligible_at: Option<String>,
    oldest_eligible_age_ms: Option<i64>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Occurrence {
    id: String,
    automation_id: String,
    automation_revision: u64,
    scheduled_for: String,
    kind: String,
    state: String,
    lease_owner: Option<String>,
    lease_expires_at: Option<String>,
    scheduler_generation: Option<i64>,
    fence_generation: i64,
    runs_truncated: bool,
    runs: Vec<Run>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Run {
    id: String,
    automation_id: String,
    automation_revision: u64,
    occurrence_id: Option<String>,
    authority_profile: Option<String>,
    receipt_id: Option<String>,
    session_id: Option<String>,
    status: String,
    exit_code: Option<i64>,
    started_at: String,
    timeout_at: Option<String>,
    finished_at: Option<String>,
    attempts: Vec<Attempt>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Attempt {
    id: String,
    run_id: String,
    occurrence_id: String,
    attempt_number: i64,
    occurrence_fence_generation: i64,
    dispatch_generation: i64,
    state: String,
    failure_class: Option<String>,
    prior_attempt_number: Option<i64>,
    prior_disposition: Option<String>,
    retry_classification: String,
    not_before: String,
    session_id: Option<String>,
    opened_at: String,
    settled_at: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Explanation {
    automation_id: String,
    revision: u64,
    lifecycle_state: String,
    observed_at: String,
    conditions: Vec<Condition>,
    // A daemon from before work was reported sends neither field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<Vec<WorkItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work_truncated: Option<bool>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Condition {
    code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure_class: Option<String>,
    next_step: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkItem {
    code: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    occurrence_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    not_before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deadline_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    lease_expires_at: Option<String>,
    holds_claims: bool,
    next_step: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(view: View<'_>, payload: Value) -> Value {
        json!({"ok": true, "accepted": true, "status": "completed",
            "action": view.action(), "event": {"action": view.action(), "payload": payload}})
    }

    fn run_fixture() -> Value {
        json!({"id": "run-1", "automationId": "routine-1", "automationRevision": 1,
            "status": "recovery_required", "startedAt": "2026-10-18T00:00:00Z",
            "logJson": "private sentinel", "outputCommit": "private sentinel",
            "attempts": [{"id": "attempt-1", "runId": "run-1", "occurrenceId": "occurrence-1",
                "attemptNumber": 2, "occurrenceFenceGeneration": 4, "dispatchGeneration": 6,
                "state": "recovery_required", "retryClassification": "ambiguous",
                "notBefore": "2026-10-18T00:00:00Z", "openedAt": "2026-10-18T00:00:00Z",
                "adoptionKey": "private sentinel", "stateReason": "private sentinel"}]})
    }

    #[test]
    fn inspection_minimizes_nested_records_without_hiding_recovery_or_truncation() {
        let occurrence = json!({"id": "occurrence-1", "automationId": "routine-1",
            "automationRevision": 1, "scheduledFor": "2026-10-18T00:00:00Z", "kind": "scheduled",
            "state": "recovery_required", "fenceGeneration": 4, "runsTruncated": true,
            "failureReason": "private sentinel", "runs": [run_fixture()]});
        let view = View::Occurrence("occurrence-1");
        let output = project(view, &response(view, json!({"occurrence": occurrence}))).unwrap();
        assert!(!output.to_string().contains("private sentinel"));
        assert_eq!(output["occurrence"]["runsTruncated"], true);
        assert_eq!(
            output["occurrence"]["runs"][0]["status"],
            "recovery_required"
        );
        let attempt = &output["occurrence"]["runs"][0]["attempts"][0];
        assert_eq!(attempt["dispatchGeneration"], 6);
        assert_eq!(attempt["retryClassification"], "ambiguous");
        assert_eq!(attempt["settledAt"], Value::Null);

        let view = View::Attempts("run-1");
        let attempts = project(view, &response(view, json!({"run": run_fixture()}))).unwrap();
        assert_eq!(attempts["attempts"][0], *attempt);
        assert_eq!(attempts["runId"], "run-1");
        assert!(attempts.get("run").is_none());

        let mut unknown = run_fixture();
        unknown["status"] = json!("future_unknown_state");
        unknown["attempts"][0]["state"] = json!("future_unknown_state");
        let view = View::Run("run-1");
        let output = project(view, &response(view, json!({"run": unknown}))).unwrap();
        assert_eq!(output["run"]["status"], "future_unknown_state");
        assert_eq!(
            output["run"]["attempts"][0]["state"],
            "future_unknown_state"
        );
    }

    #[test]
    fn inspection_rejects_missing_mismatched_and_malformed_records_privately() {
        let view = View::Run("run-1");
        assert_eq!(
            project(view, &response(view, json!({"run": null})))
                .unwrap_err()
                .to_string(),
            "automation run was not found"
        );
        let valid = response(view, json!({"run": run_fixture()}));
        for path in [
            "/ok",
            "/accepted",
            "/status",
            "/action",
            "/event/action",
            "/event/payload/run/id",
            "/event/payload/run/attempts",
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(path).unwrap() = json!("private sentinel");
            assert_eq!(
                project(view, &invalid).unwrap_err().to_string(),
                "automation inspection response is invalid",
                "{path}"
            );
        }
        assert!(project(view, &json!({})).is_err());
        let occurrence = View::Occurrence("occurrence-1");
        for payload in [
            json!({}),
            json!({"occurrence": {}}),
            json!({"occurrence": "private sentinel"}),
        ] {
            assert_eq!(
                project(occurrence, &response(occurrence, payload))
                    .unwrap_err()
                    .to_string(),
                "automation inspection response is invalid"
            );
        }
        assert_eq!(
            project(
                occurrence,
                &response(occurrence, json!({"occurrence": null}))
            )
            .unwrap_err()
            .to_string(),
            "automation occurrence was not found"
        );
        for id in ["", " secret", "secret\n", "\u{1b}[31m"] {
            assert_eq!(
                View::Run(id).request().unwrap_err().to_string(),
                "automation inspection id is invalid"
            );
        }
    }

    #[test]
    fn scheduler_projection_accepts_real_empty_store_without_claiming_health() {
        let temp = tempfile::tempdir().unwrap();
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        let (status, result) = crate::control_plane::route_action(
            View::Status.request().unwrap(),
            &conn,
            &crate::api::NoopSessionRuntime,
        );
        assert_eq!(status, 200);
        let response = serde_json::to_value(result).unwrap();
        let output = project(View::Status, &response).unwrap();
        assert_eq!(output["scheduler"]["authorityAssigned"], false);
        assert_eq!(output["scheduler"]["lastPass"], Value::Null);
        assert_eq!(output["scheduler"]["queue"]["recoveryRequired"], 0);
        assert!(output.get("healthy").is_none());
        for path in [
            "/event/payload/scheduler/authorityAssigned",
            "/event/payload/scheduler/queue/planned",
            "/event/payload/scheduler/lastPass",
        ] {
            let mut invalid = response.clone();
            *invalid.pointer_mut(path).unwrap() = json!("private sentinel");
            assert_eq!(
                project(View::Status, &invalid).unwrap_err().to_string(),
                "automation inspection response is invalid",
                "{path}"
            );
        }
    }

    #[test]
    fn explanation_projection_round_trips_a_real_store_and_rejects_forgeries() {
        let temp = tempfile::tempdir().unwrap();
        let conn = crate::store::open_store(&temp.path().join("store.sqlite")).unwrap();
        let definition = crate::automations::definition::RoutineDefinition::from_json(&json!({
            "schemaVersion": 1, "id": "daily", "name": "daily", "status": "PAUSED",
            "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc", "misfire": "latest",
            "overlap": "forbid", "timeoutMinutes": 30, "runtime": "coven-code",
            "cwd": "/work/project", "prompt": "private sentinel"
        }))
        .unwrap();
        crate::automations::store::insert_definition(&conn, &definition).unwrap();
        // A retry waiting, and a lease running, until far beyond the real
        // clock this test reads; a stale claim, a lease long expired, a
        // failed attempt held for an operator retry, and a run whose session
        // has finished.
        conn.execute_batch(
            "INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, state, attempt, created_at, updated_at)
             VALUES ('o-retry', 'daily', '2026-10-21T09:00:00.000Z', 'planned', 1,
                     '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, runtime, status, started_at, timeout_at)
             VALUES ('r-retry', 'daily', 'o-retry', 'coven-code', 'running',
                     '2026-10-21T09:00:00.000Z', '2099-01-01T01:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 opened_at)
             VALUES ('a-retry', 'r-retry', 'o-retry', 1, 'r-retry-key', 1, 'adopted',
                     'initial', '2099-01-01T00:00:00.000Z', '2026-10-21T09:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 lease_expires_at, created_at, updated_at)
             VALUES ('o-claimed', 'daily', '2026-10-20T09:00:00.000Z', 'manual', 'claimed', 1,
                     'operator', '2099-01-01T02:00:00.000Z', '2026-10-01T00:00:00.000Z',
                     '2026-10-01T00:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 lease_expires_at, created_at, updated_at)
             VALUES ('o-stale', 'daily', '2026-10-18T09:00:00.000Z', 'scheduled', 'claimed', 1,
                     'daemon', NULL, '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z'),
                    ('o-lapsed', 'daily', '2026-10-19T09:00:00.000Z', 'manual', 'claimed', 1,
                     'operator', '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z',
                     '2026-10-01T00:00:00.000Z'),
                    ('o-hold', 'daily', '2026-10-17T09:00:00.000Z', 'manual', 'claimed', 1,
                     'operator', NULL, '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, runtime, status, started_at, timeout_at)
             VALUES ('r-hold', 'daily', 'o-hold', 'coven-code', 'running',
                     '2026-10-17T09:00:00.000Z', '2099-01-01T03:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 opened_at)
             VALUES ('a-hold', 'r-hold', 'o-hold', 1, 'r-hold-key', 1, 'failed', 'initial',
                     '2026-10-17T09:00:00.000Z', '2026-10-17T09:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 created_at, updated_at)
             VALUES ('o-done', 'daily', '2026-10-16T09:00:00.000Z', 'manual', 'running', 1,
                     'operator', '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO sessions
                (id, project_root, harness, title, status, exit_code, created_at, updated_at)
             VALUES ('s-done', '/work/project', 'codex', 'private sentinel', 'completed', 0,
                     '2026-10-16T09:00:00.000Z', '2026-10-16T09:30:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, session_id, runtime, status, started_at)
             VALUES ('r-done', 'daily', 'o-done', 's-done', 'coven-code', 'running',
                     '2026-10-16T09:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 session_id, opened_at)
             VALUES ('a-done', 'r-done', 'o-done', 1, 'r-done-key', 1, 'started', 'initial',
                     '2026-10-16T09:00:00.000Z', 's-done', '2026-10-16T09:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 created_at, updated_at)
             VALUES ('o-late', 'daily', '2026-10-15T09:00:00.000Z', 'manual', 'running', 1,
                     'operator', '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO sessions
                (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('s-late', '/work/project', 'codex', 'private sentinel', 'running',
                     '2026-10-15T09:00:00.000Z', '2026-10-15T09:00:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, session_id, runtime, status, started_at,
                 timeout_at)
             VALUES ('r-late', 'daily', 'o-late', 's-late', 'coven-code', 'running',
                     '2026-10-15T09:00:00.000Z', '2026-10-15T10:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 session_id, opened_at)
             VALUES ('a-late', 'r-late', 'o-late', 1, 'r-late-key', 1, 'started', 'initial',
                     '2026-10-15T09:00:00.000Z', 's-late', '2026-10-15T09:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 lease_expires_at, created_at, updated_at)
             VALUES ('o-launch', 'daily', '2026-10-14T09:00:00.000Z', 'manual', 'claimed', 1,
                     'operator', '2026-10-14T10:00:00.000Z', '2026-10-01T00:00:00.000Z',
                     '2026-10-01T00:00:00.000Z');
             INSERT INTO sessions
                (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('s-launch', '/work/project', 'codex', 'private sentinel', 'created',
                     '2026-10-14T09:00:00.000Z', '2026-10-14T09:00:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, session_id, runtime, status, started_at)
             VALUES ('r-launch', 'daily', 'o-launch', 's-launch', 'coven-code', 'running',
                     '2026-10-14T09:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 session_id, opened_at)
             VALUES ('a-launch', 'r-launch', 'o-launch', 1, 'r-launch-key', 1, 'dispatching',
                     'initial', '2026-10-14T09:00:00.000Z', 's-launch',
                     '2026-10-14T09:00:00.000Z');
             INSERT INTO automation_occurrences
                (id, automation_id, scheduled_for, kind, state, attempt, lease_owner,
                 created_at, updated_at)
             VALUES ('o-cancel', 'daily', '2026-10-13T09:00:00.000Z', 'manual', 'running', 1,
                     'operator', '2026-10-01T00:00:00.000Z', '2026-10-01T00:00:00.000Z');
             INSERT INTO sessions
                (id, project_root, harness, title, status, created_at, updated_at)
             VALUES ('s-cancel', '/work/project', 'codex', 'private sentinel', 'running',
                     '2026-10-13T09:00:00.000Z', '2026-10-13T09:00:00.000Z');
             INSERT INTO automation_runs
                (id, automation_id, occurrence_id, session_id, runtime, status, started_at)
             VALUES ('r-cancel', 'daily', 'o-cancel', 's-cancel', 'coven-code', 'running',
                     '2026-10-13T09:00:00.000Z');
             INSERT INTO automation_attempts
                (id, run_id, occurrence_id, attempt_number, adoption_key,
                 occurrence_fence_generation, state, retry_classification, not_before,
                 session_id, opened_at)
             VALUES ('a-cancel', 'r-cancel', 'o-cancel', 1, 'r-cancel-key', 1, 'started',
                     'initial', '2026-10-13T09:00:00.000Z', 's-cancel',
                     '2026-10-13T09:00:00.000Z');
             INSERT INTO automation_cancellations
                (adoption_key, request_digest, automation_id, run_id, attempt_id, session_id,
                 scope, requested_by_json, reason, state, requested_at, execution_expires_at)
             VALUES ('cancel-key', 'digest', 'daily', 'r-cancel', 'a-cancel', 's-cancel', 'run',
                     '{\"principalId\":\"operator\"}', 'private sentinel', 'requested',
                     '2026-10-13T09:00:00.000Z', '2026-10-13T09:00:30.000Z');",
        )
        .unwrap();
        // A held authority names the claims its next pass releases.
        let _leadership = crate::automations::leadership::SchedulerLeadership::acquire(
            temp.path(),
            &conn,
            UtcTime::now(),
        )
        .unwrap();
        let view = View::Explain("daily");
        let (status, result) = crate::control_plane::route_action(
            view.request().unwrap(),
            &conn,
            &crate::api::NoopSessionRuntime,
        );
        assert_eq!(status, 200);
        let response = serde_json::to_value(result).unwrap();
        let output = project(view, &response).unwrap();
        assert_eq!(output["schemaVersion"], "coven.automations.inspection.v1");
        assert_eq!(output["explanation"]["lifecycleState"], "paused");
        assert_eq!(
            output["explanation"]["conditions"],
            json!([{"code": "not_active", "nextStep": "activate_if_intended"}])
        );
        assert_eq!(
            output["explanation"]["work"],
            json!([{
                "code": "cancellation_expired", "occurrenceId": "o-cancel", "runId": "r-cancel",
                "at": "2026-10-13T09:00:00.000Z", "holdsClaims": true,
                "nextStep": "await_cancellation"
            }, {
                "code": "launch_abandoned", "occurrenceId": "o-launch", "runId": "r-launch",
                "at": "2026-10-14T09:00:00.000Z", "leaseExpiresAt": "2026-10-14T10:00:00.000Z",
                "holdsClaims": true, "nextStep": "await_settlement"
            }, {
                "code": "timeout_expired", "occurrenceId": "o-late", "runId": "r-late",
                "at": "2026-10-15T09:00:00.000Z", "deadlineAt": "2026-10-15T10:00:00.000Z",
                "holdsClaims": true, "nextStep": "await_settlement"
            }, {
                "code": "session_finished", "occurrenceId": "o-done", "runId": "r-done",
                "at": "2026-10-16T09:00:00.000Z", "holdsClaims": true,
                "nextStep": "await_settlement"
            }, {
                "code": "retry_held", "occurrenceId": "o-hold", "runId": "r-hold",
                "at": "2026-10-17T09:00:00.000Z", "deadlineAt": "2099-01-01T03:00:00.000Z",
                "holdsClaims": true, "nextStep": "await_settlement"
            }, {
                "code": "claim_stale", "occurrenceId": "o-stale",
                "at": "2026-10-18T09:00:00.000Z", "holdsClaims": true,
                "nextStep": "await_scheduler_pass"
            }, {
                "code": "lease_expired", "occurrenceId": "o-lapsed",
                "at": "2026-10-19T09:00:00.000Z", "leaseExpiresAt": "2026-10-01T00:00:00.000Z",
                "holdsClaims": true, "nextStep": "await_settlement"
            }, {
                "code": "in_flight", "occurrenceId": "o-claimed", "state": "claimed",
                "at": "2026-10-20T09:00:00.000Z", "leaseExpiresAt": "2099-01-01T02:00:00.000Z",
                "holdsClaims": true, "nextStep": "inspect_occurrence"
            }, {
                "code": "retry_waiting", "occurrenceId": "o-retry", "runId": "r-retry",
                "at": "2026-10-21T09:00:00.000Z", "notBefore": "2099-01-01T00:00:00.000Z",
                "deadlineAt": "2099-01-01T01:00:00.000Z", "holdsClaims": true,
                "nextStep": "await_retry"
            }])
        );
        assert_eq!(output["explanation"]["workTruncated"], false);
        assert!(!output.to_string().contains("private sentinel"));
        for (path, value) in [
            ("/event/payload/explanation/automationId", json!("other")),
            ("/event/payload/explanation/conditions", json!([])),
            ("/event/payload/explanation/revision", json!(-1)),
            ("/event/payload/explanation/conditions/0/code", json!(1)),
            ("/event/payload/explanation/work", json!("private sentinel")),
            ("/event/payload/explanation/workTruncated", json!("false")),
            ("/event/payload/explanation", json!("private sentinel")),
            ("/event/action", json!("coven.automations.run.get.v1")),
        ] {
            let mut invalid = response.clone();
            *invalid.pointer_mut(path).unwrap() = value;
            assert_eq!(
                project(view, &invalid).unwrap_err().to_string(),
                "automation inspection response is invalid",
                "{path}"
            );
        }
        // An older daemon reports no work at all; half of it is a forgery.
        let without = |fields: &[&str]| {
            let mut response = response.clone();
            let explanation = response
                .pointer_mut("/event/payload/explanation")
                .unwrap()
                .as_object_mut()
                .unwrap();
            for field in fields {
                explanation.remove(*field).unwrap();
            }
            project(view, &response)
        };
        let older = without(&["work", "workTruncated"]).unwrap();
        assert_eq!(older["explanation"].get("work"), None);
        assert_eq!(older["explanation"].get("workTruncated"), None);
        for field in ["work", "workTruncated"] {
            assert_eq!(
                without(&[field]).unwrap_err().to_string(),
                "automation inspection response is invalid",
                "{field}"
            );
        }
    }

    #[test]
    fn only_typed_explain_refusals_get_their_own_message() {
        let explain = View::Explain("daily");
        let body = |action: &str, code: &str| {
            serde_json::to_vec(&json!({
                "action": action,
                "error": {"code": code, "message": "private sentinel"}
            }))
            .unwrap()
        };
        let action = explain.action();
        assert_eq!(
            known_refusal(explain, 404, &body(action, "NOT_FOUND")),
            Some("automation routine was not found")
        );
        assert_eq!(
            known_refusal(explain, 410, &body(action, "GONE_TOMBSTONED")),
            Some("automation routine is tombstoned")
        );
        for (view, status, refusal) in [
            (
                explain,
                404,
                body("coven.automations.run.get.v1", "NOT_FOUND"),
            ),
            (explain, 404, body(action, "GONE_TOMBSTONED")),
            (explain, 410, body(action, "NOT_FOUND")),
            (explain, 500, body(action, "INTERNAL")),
            (explain, 404, b"private sentinel".to_vec()),
            (
                View::Run("daily"),
                404,
                body("coven.automations.run.get.v1", "NOT_FOUND"),
            ),
        ] {
            assert_eq!(known_refusal(view, status, &refusal), None, "{status}");
        }
    }

    #[test]
    fn reconcile_without_dry_run_is_refused_before_any_request() {
        // The refusal comes before Coven home, endpoint discovery or a
        // request: with --dry-run the same call would reach for the daemon.
        let error = reconcile("run-1", false, true).unwrap_err();
        assert_eq!(error.to_string(), RECONCILE_NEEDS_DRY_RUN);
        assert!(RECONCILE_NEEDS_DRY_RUN.contains("--dry-run"));
    }

    #[test]
    fn a_reconcile_preview_asks_for_one_run_by_id() {
        assert_eq!(
            View::Reconcile("run-1").request().unwrap(),
            json!({"action": "coven.automations.run.reconcile.preview.v1", "runId": "run-1"})
        );
        for invalid in ["", " run-1", "run\u{7}1"] {
            assert!(View::Reconcile(invalid).request().is_err(), "{invalid:?}");
        }
    }

    fn reconcile_fixture() -> Value {
        json!({"runId": "run-1", "occurrenceId": "occurrence-1", "automationId": "notes",
        "observedAt": "2026-10-05T09:00:00.000Z", "runStatus": "running",
        "occurrenceState": "recovery_required",
        "attempt": {"number": 1, "state": "ambiguous"}, "sessionStatus": "orphaned",
        "held": true, "externalEffect": "undetermined",
        "findings": ["attempt_ambiguous", "session_orphaned"],
        "determinations": [
            {"determination": "failed_deterministic", "accepted": true,
                "resultingState": "failed"},
            {"determination": "retry_with_new_attempt", "accepted": false,
                "refusalCode": "DEADLINE_EXCEEDED"}
        ]})
    }

    #[test]
    fn reconcile_projection_keeps_the_preview_and_rejects_forgeries() {
        let view = View::Reconcile("run-1");
        let output = project(
            view,
            &response(view, json!({"reconcile": reconcile_fixture()})),
        )
        .unwrap();
        assert_eq!(output["schemaVersion"], "coven.automations.inspection.v1");
        assert_eq!(output["reconcile"], reconcile_fixture());

        // Fields the contract does not name are dropped, never shown: a later
        // daemon may add one, and a forged one may carry private text.
        let mut extended = reconcile_fixture();
        extended["sessionId"] = json!("private sentinel");
        extended["failureReason"] = json!("private sentinel");
        extended["attempt"]["adoptionKey"] = json!("private sentinel");
        extended["determinations"][1]["message"] = json!("private sentinel");
        let output = project(view, &response(view, json!({"reconcile": extended}))).unwrap();
        assert_eq!(output["reconcile"], reconcile_fixture());

        type Forgery = fn(&mut Value);
        let forgeries: [(&str, Forgery); 5] = [
            ("another run", |preview| preview["runId"] = json!("run-2")),
            ("held without an undetermined effect", |preview| {
                preview["externalEffect"] = Value::Null;
            }),
            ("findings on a run that is not held", |preview| {
                preview["held"] = json!(false);
                preview["externalEffect"] = Value::Null;
            }),
            ("accepted without a resulting state", |preview| {
                preview["determinations"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("resultingState");
            }),
            ("refused without a code", |preview| {
                preview["determinations"][1]
                    .as_object_mut()
                    .unwrap()
                    .remove("refusalCode");
            }),
        ];
        for (forgery, edit) in forgeries {
            let mut preview = reconcile_fixture();
            edit(&mut preview);
            assert!(
                project(view, &response(view, json!({"reconcile": preview}))).is_err(),
                "{forgery}"
            );
        }
    }

    #[test]
    fn only_typed_reconcile_refusals_get_their_own_message() {
        let reconcile = View::Reconcile("run-1");
        let action = reconcile.action();
        let typed = |action: &str, code: &str| {
            serde_json::to_vec(&json!({
                "action": action,
                "error": {"code": code, "message": "private sentinel"}
            }))
            .unwrap()
        };
        assert_eq!(
            known_refusal(reconcile, 404, &typed(action, "NOT_FOUND")),
            Some("automation run was not found")
        );
        assert_eq!(
            known_refusal(reconcile, 403, &typed(action, "AUTHORITY_REQUIRED")),
            Some("reconcile previews require the owner's local daemon connection")
        );
        // A daemon from before the preview does not know the action.
        let unknown = serde_json::to_vec(&json!({
            "ok": false, "accepted": false, "action": action, "status": "rejected",
            "reason": format!("unknown action `{action}`")
        }))
        .unwrap();
        assert_eq!(
            known_refusal(reconcile, 400, &unknown),
            Some("this Coven daemon does not offer reconcile previews; upgrade it")
        );
        for (status, refusal) in [
            (404, typed("coven.automations.run.get.v1", "NOT_FOUND")),
            (400, typed(action, "VALIDATION_FAILED")),
            (500, typed(action, "INTERNAL")),
            (404, b"private sentinel".to_vec()),
        ] {
            assert_eq!(known_refusal(reconcile, status, &refusal), None, "{status}");
        }
    }
}
