//! Owner-local run cancellation. Only the daemon resolves the target, adopts
//! the request and decides whether a stop is confirmed.
use anyhow::{anyhow, bail, Result};
use coven_client::{DaemonClient, DaemonEndpoint};
use serde_json::{json, Value};

use super::command_envelope::ACTION;
use super::contract::types::{CommandReason, MissionId, RunId};

const GET: &str = "coven.automations.run.get.v1";
const COMMAND: &str = "run.cancel.v1";
const VERSION: &str = "coven.automations.v1";

pub(crate) fn parse_run(value: &str) -> Result<RunId, &'static str> {
    RunId::new(value.to_owned()).map_err(|_| "invalid automation run id")
}

pub(crate) fn parse_reason(value: &str) -> Result<CommandReason, &'static str> {
    CommandReason::new(value.to_owned()).map_err(|_| "reason must contain at most 500 characters")
}

pub(crate) fn run(run: RunId, reason: Option<CommandReason>, as_json: bool) -> Result<()> {
    let home = crate::paths::coven_home_dir()
        .map_err(|_| anyhow!("cannot resolve Coven home for automation cancellation"))?;
    let endpoint = DaemonEndpoint::discover(home).map_err(|_| {
        anyhow!("owner-local Coven daemon unavailable. Check `coven daemon status`")
    })?;
    if !endpoint.is_owner_local() {
        bail!("automation cancellation requires owner-local daemon IPC");
    }
    let mut client = DaemonClient::new(endpoint);
    let id = run.as_str();
    let outcome = execute(id, reason.as_ref().map(CommandReason::as_str), |body| {
        let reply = client
            .request_json("POST", "/api/v1/actions", Some(body))
            .ok()?;
        Some((reply.status, serde_json::from_slice(&reply.body).ok()?))
    })?;
    println!("{}", outcome.render(id, as_json));
    if outcome != Outcome::Cancelled {
        bail!("automation cancellation is not confirmed");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Cancelled,
    Pending,
    Recovery,
}

impl Outcome {
    // Only the caller's validated id and fixed values leave this command.
    fn render(self, id: &str, as_json: bool) -> String {
        let (status, next) = match self {
            Self::Cancelled => ("cancelled", None),
            Self::Pending => ("pending", Some(format!("coven automations run {id}"))),
            Self::Recovery => (
                "recovery_required",
                Some(format!("coven automations reconcile {id} --dry-run")),
            ),
        };
        if as_json {
            let mut output = json!({"schemaVersion": "coven.automations.cancel.v1", "runId": id, "status": status});
            if let Some(command) = next {
                output["nextStep"] = json!(command);
            }
            return output.to_string();
        }
        let mut text = match self {
            Self::Cancelled => format!("Automation run {id} was cancelled."),
            Self::Pending => format!("Cancellation is pending for automation run {id}."),
            Self::Recovery => format!("Automation run {id} needs recovery."),
        };
        if let Some(command) = next {
            text.push_str(&format!("\nCheck with `{command}`"));
        }
        text
    }
}

type Reply = Option<(u16, Value)>;

// The run projection includes both the automation and its occurrence. A
// mission retains its exact automation and occurrence ids after settlement.
fn inspect(id: &str, send: &mut impl FnMut(&Value) -> Reply) -> Result<&'static str> {
    let Some((200, body)) = send(&json!({"action": GET, "id": id})) else {
        bail!("cannot read the run from the owner-local daemon. Check `coven daemon status`");
    };
    let run = &body["event"]["payload"]["run"];
    if body["action"] != GET
        || body["event"]["action"] != GET
        || body["ok"] != true
        || body["accepted"] != true
        || body["status"] != "completed"
        || !body["error"].is_null()
    {
        bail!("automation run read response is invalid");
    }
    if body["event"]["payload"].get("run") == Some(&Value::Null) {
        bail!("automation run was not found");
    }
    let automation = run["automationId"].as_str().unwrap_or_default();
    let occurrence = run["occurrenceId"].as_str().unwrap_or_default();
    if run["id"] != id
        || !super::lease_cli::valid_id(automation)
        || !super::lease_cli::valid_id(occurrence)
    {
        bail!("automation run identity is invalid");
    }
    if MissionId::new(automation.to_owned()).is_ok() && occurrence == format!("occ-{automation}") {
        bail!("this run belongs to a mission. Use `coven missions cancel`");
    }
    [
        "running",
        "succeeded",
        "failed",
        "timed_out",
        "cancelled",
        "ambiguous",
        "recovery_required",
    ]
    .into_iter()
    .find(|state| run["status"] == *state)
    .ok_or_else(|| anyhow!("automation run state is invalid"))
}

fn execute(
    id: &str,
    reason: Option<&str>,
    mut send: impl FnMut(&Value) -> Reply,
) -> Result<Outcome> {
    let observed = inspect(id, &mut send)?;
    // Even a terminal read may follow our own successful cancellation. The
    // daemon compares the prior adoption and digest before checking that a
    // fresh request still targets the running run, in the same transaction.
    // The reason belongs in the digest only, so a changed reason is refused.
    let key = format!("cli-cancel-running-{id}");
    let mut payload = json!({"runId": id});
    if let Some(reason) = reason {
        payload["reason"] = json!(reason);
    }
    let request = json!({
        "action": ACTION,
        "envelope": {
            "schemaVersion": VERSION,
            "command": COMMAND,
            "adoptionKey": key,
            "origin": {"principal": {"principalId": "principal:coven-cli"}, "channel": "cli"},
            "intent": {"statement": "Cancel this automation run."},
            "payload": payload
        }
    });
    let unknown = || {
        anyhow!("automation cancellation outcome is unknown. Check `coven automations run {id}` before repeating the same request")
    };
    let (status, body) = send(&request).ok_or_else(unknown)?;
    let result = &body["result"];
    if body["action"] != ACTION
        || result["schemaVersion"] != VERSION
        || result["command"] != COMMAND
        || result["adoptionKey"] != key
    {
        return Err(unknown());
    }
    let payload = &result["result"];
    if status == 200
        && body["ok"] == true
        && body["accepted"] == true
        && body["status"] == "completed"
        && body["error"].is_null()
        && result["error"].is_null()
        && matches!(result["outcome"].as_str(), Some("committed" | "replayed"))
        && body["event"]["action"] == "coven.automations.run.cancel.v1"
        && body["event"]["payload"] == *payload
        && payload["runId"] == id
    {
        return match payload["status"].as_str() {
            Some("cancelled") => Ok(Outcome::Cancelled),
            Some("recovery_required") => Ok(Outcome::Recovery),
            _ => Err(unknown()),
        };
    }
    let error = &result["error"];
    if body["ok"] != false
        || body["accepted"] != false
        || body["status"] != "rejected"
        || result["outcome"] != "rejected"
        || body["error"] != *error
        || error["httpStatus"] != status
    {
        return Err(unknown());
    }
    match (status, error["code"].as_str()) {
        (409, Some("CANCEL_PENDING")) => Ok(Outcome::Pending),
        (409, Some("ADOPTION_REPLAY_MISMATCH")) => bail!(
            "the cancellation request differs from the original. Repeat it with the same reason"
        ),
        (422, Some("ILLEGAL_TRANSITION")) => {
            // Settlement can win between the read and the atomic decision.
            let state = if observed == "running" {
                inspect(id, &mut send).unwrap_or(observed)
            } else {
                observed
            };
            match state {
                "running" => bail!(
                    "the run was running at inspection but cancellation was refused. Check `coven automations run {id}`"
                ),
                "cancelled" => bail!("the run already settled by cancellation"),
                "ambiguous" | "recovery_required" => bail!(
                    "the run needs recovery ({state}). Check `coven automations reconcile {id} --dry-run`"
                ),
                _ => bail!("the run already settled ({state})"),
            }
        }
        (400..=499, Some(_)) => bail!("the daemon refused automation cancellation"),
        _ => Err(unknown()),
    }
}

#[cfg(test)]
mod tests;
