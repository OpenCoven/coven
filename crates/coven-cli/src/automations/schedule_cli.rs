//! `coven automations schedule --dry-run`: an owner-local, read-only view of
//! the daemon's `schedule.preview.v1` (coven#1908). Never opens the store or
//! starts a daemon, and never prints daemon error text.

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use coven_client::{DaemonClient, DaemonEndpoint};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::schedule_preview::{parse_request, valid_id, Disposition, ACTION};

const NOT_OFFERED: &str = "this Coven daemon does not offer schedule previews; upgrade Coven, \
                           then check `coven daemon status`";

/// The command's arguments as given; `--dry-run` is required by the parser.
pub(crate) struct Args<'a> {
    pub(crate) from: &'a str,
    pub(crate) to: &'a str,
    pub(crate) automation: Option<&'a str>,
    pub(crate) observed_at: Option<&'a str>,
    pub(crate) limit: Option<u16>,
}

pub(crate) fn run(args: &Args<'_>, as_json: bool) -> Result<()> {
    let request = request(args, Utc::now())?;
    let home = crate::paths::coven_home_dir()
        .map_err(|_| anyhow!("cannot resolve Coven home for the schedule preview"))?;
    let endpoint = DaemonEndpoint::discover(home).map_err(|_| {
        anyhow!("owner-local Coven daemon unavailable; check `coven daemon status`")
    })?;
    if !endpoint.is_owner_local() {
        bail!("the schedule preview requires owner-local daemon IPC");
    }
    let unreachable = || {
        anyhow!(
            "the schedule preview could not reach a compatible owner-local daemon; check `coven \
             daemon status`"
        )
    };
    let mut client = DaemonClient::new(endpoint);
    let capabilities = client
        .request_json("GET", "/api/v1/capabilities", None)
        .map_err(|_| unreachable())?;
    if !advertises_preview(capabilities.status, &capabilities.body) {
        bail!(NOT_OFFERED);
    }
    let response = client
        .request_json("POST", "/api/v1/actions", Some(&request))
        .map_err(|_| unreachable())?;
    // Never propagate daemon error text: it can include database paths or logs.
    if response.status != 200 {
        if let Some(message) = known_refusal(response.status, &response.body) {
            bail!(message);
        }
        bail!(
            "the schedule preview was refused by the daemon (HTTP {})",
            response.status
        );
    }
    let response: Value = serde_json::from_slice(&response.body)
        .map_err(|_| anyhow!("the schedule preview response is invalid"))?;
    let preview = project(&response, &request)?;
    print!("{}", render(&preview, as_json)?);
    Ok(())
}

/// The request, checked with the daemon's own rules against this machine's
/// clock before anything is sent. The messages are this command's, not the
/// daemon's.
fn request(args: &Args<'_>, now: DateTime<Utc>) -> Result<Value> {
    let mut request = json!({"action": ACTION, "from": args.from, "to": args.to});
    if let Some(id) = args.automation {
        request["id"] = json!(id);
    }
    if let Some(observed_at) = args.observed_at {
        request["observedAt"] = json!(observed_at);
    }
    if let Some(limit) = args.limit {
        request["limit"] = json!(limit);
    }
    parse_request(&request, now).map_err(|reason| anyhow!("schedule preview: {reason}"))?;
    Ok(request)
}

/// Whether the daemon's capability catalog lists the preview action under
/// `coven.automations`. An older daemon does not, and is never asked.
fn advertises_preview(status: u16, body: &[u8]) -> bool {
    if status != 200 {
        return false;
    }
    let Ok(catalog) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    catalog["capabilities"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|capability| capability["id"] == "coven.automations")
        .filter_map(|capability| capability["actions"].as_array())
        .flatten()
        .any(|action| action == ACTION)
}

/// A typed refusal an operator can act on, recognized by status, code and
/// action together. Its message is still never shown.
fn known_refusal(status: u16, body: &[u8]) -> Option<&'static str> {
    let body: Value = serde_json::from_slice(body).ok()?;
    if body["action"] != ACTION {
        return None;
    }
    match (status, body["error"]["code"].as_str()?) {
        (404, "NOT_FOUND") => Some("automation routine was not found"),
        (410, "GONE_TOMBSTONED") => Some("automation routine is tombstoned"),
        (400, "VALIDATION_FAILED") => Some(
            "the daemon refused the preview window; check --from, --to, --observed-at and \
             --limit against the daemon's clock",
        ),
        _ => None,
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviewDto {
    observed_at: String,
    from: String,
    to: String,
    rows: Vec<RowDto>,
    truncated: bool,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RowDto {
    automation_id: String,
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    slot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    local_slot: Option<String>,
    disposition: Disposition,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurrence_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    occurrence_revision: Option<u64>,
}

fn instant(text: &str) -> Option<DateTime<Utc>> {
    crate::timestamp::parse_rfc3339(text)
        .ok()
        .map(|instant| instant.with_timezone(&Utc))
}

/// Accepts only the preview this command asked for, with the fields the
/// contract names: ids without controls, parseable times inside the window,
/// and slot fields exactly where a disposition describes a slot.
fn project(response: &Value, request: &Value) -> Result<PreviewDto> {
    let invalid = || anyhow!("the schedule preview response is invalid");
    if response["ok"] != true
        || response["accepted"] != true
        || response["status"] != "completed"
        || response["action"] != ACTION
        || response["event"]["action"] != ACTION
    {
        return Err(invalid());
    }
    let preview: PreviewDto =
        serde_json::from_value(response["event"]["payload"]["preview"].clone())
            .map_err(|_| invalid())?;
    let asked = |field: &str| request[field].as_str().and_then(instant);
    let (from, to) = (
        asked("from").ok_or_else(invalid)?,
        asked("to").ok_or_else(invalid)?,
    );
    if instant(&preview.from) != Some(from)
        || instant(&preview.to) != Some(to)
        || instant(&preview.observed_at).is_none()
    {
        return Err(invalid());
    }
    let only = request["id"].as_str();
    for row in &preview.rows {
        let slotted = !matches!(
            row.disposition,
            Disposition::SkippedNotActive
                | Disposition::SkippedQuarantined
                | Disposition::SkippedDefinitionUnavailable
                | Disposition::SkippedNotScheduled
        );
        let slot = row.slot.as_deref().map(instant);
        let in_window = matches!(slot, Some(Some(slot)) if slot >= from && slot < to);
        let local = row
            .local_slot
            .as_deref()
            .map(crate::timestamp::parse_rfc3339);
        let fenced = row.disposition == Disposition::AlreadyPlanned;
        if !valid_id(&row.automation_id)
            || only.is_some_and(|id| id != row.automation_id)
            || slotted != in_window
            || slotted != matches!(local, Some(Ok(_)))
            || (!slotted && (slot.is_some() || local.is_some()))
            || fenced != row.occurrence_id.as_deref().is_some_and(valid_id)
            || fenced != row.occurrence_revision.is_some()
        {
            return Err(invalid());
        }
    }
    Ok(preview)
}

/// Serializes only the checked DTO. The text form lists rows in slot order,
/// so routines that share a minute sit together.
fn render(preview: &PreviewDto, as_json: bool) -> Result<String> {
    if as_json {
        let output = json!({
            "schemaVersion": "coven.automations.inspection.v1",
            "preview": preview,
        });
        return Ok(format!("{}\n", serde_json::to_string_pretty(&output)?));
    }
    let mut text = format!(
        "Schedule preview (owner-local, read-only)\nWindow {} to {}, observed at {}.\n\
         Overlap and admission are decided when each slot arrives.\n",
        preview.from, preview.to, preview.observed_at
    );
    let mut rows: Vec<&RowDto> = preview.rows.iter().collect();
    rows.sort_by(|left, right| {
        (left.slot.as_deref(), &left.automation_id)
            .cmp(&(right.slot.as_deref(), &right.automation_id))
    });
    if rows.is_empty() {
        text.push_str("No slots in this window.\n");
    }
    for row in rows {
        let disposition = serde_json::to_value(row.disposition)?;
        let disposition = disposition.as_str().unwrap_or_default();
        match (&row.slot, &row.local_slot) {
            (Some(slot), Some(local)) => text.push_str(&format!(
                "{slot}  {local}  {}  {disposition}\n",
                row.automation_id
            )),
            _ => text.push_str(&format!("{}  {disposition}\n", row.automation_id)),
        }
    }
    if preview.truncated {
        text.push_str("More rows exist; raise --limit or narrow the window.\n");
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args<'a>() -> Args<'a> {
        Args {
            from: "2027-01-04T00:00:00Z",
            to: "2027-01-06T00:00:00Z",
            automation: Some("daily"),
            observed_at: None,
            limit: None,
        }
    }

    fn now() -> DateTime<Utc> {
        instant("2027-01-04T00:00:00Z").unwrap()
    }

    fn answer(rows: Value) -> Value {
        json!({
            "ok": true, "accepted": true, "status": "completed", "action": ACTION,
            "event": {"action": ACTION, "payload": {"preview": {
                "observedAt": "2027-01-04T00:00:00.000Z",
                "from": "2027-01-04T00:00:00.000Z",
                "to": "2027-01-06T00:00:00.000Z",
                "rows": rows,
                "truncated": false,
            }}},
        })
    }

    fn slot_row(slot: &str, disposition: &str) -> Value {
        json!({
            "automationId": "daily", "revision": 1, "slot": slot,
            "localSlot": slot.replace(".000Z", "+00:00"), "disposition": disposition,
        })
    }

    #[test]
    fn requests_are_checked_before_they_reach_the_daemon() {
        let request = request(&args(), now()).unwrap();
        assert_eq!(
            request,
            json!({"action": ACTION, "from": "2027-01-04T00:00:00Z",
                   "to": "2027-01-06T00:00:00Z", "id": "daily"})
        );
        for (change, reason) in [
            (
                Args {
                    to: "2027-01-04T00:00:00Z",
                    ..args()
                },
                "`to` must be after `from`",
            ),
            (
                Args {
                    to: "2027-01-20T00:00:00Z",
                    ..args()
                },
                "at most 15 days",
            ),
            (
                Args {
                    from: "monday",
                    ..args()
                },
                "`from` must be an RFC 3339",
            ),
            (
                Args {
                    automation: Some("two\nlines"),
                    ..args()
                },
                "`id` is not a valid",
            ),
            (
                Args {
                    observed_at: Some("2027-01-03T00:00:00Z"),
                    ..args()
                },
                "`observedAt` may not",
            ),
            (
                Args {
                    limit: Some(501),
                    ..args()
                },
                "`limit` must be between",
            ),
        ] {
            let error = super::request(&change, now()).unwrap_err().to_string();
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn only_a_daemon_that_advertises_the_preview_is_asked() {
        let catalog = |actions: Value| {
            serde_json::to_vec(&json!({"capabilities": [
                {"id": "coven.sessions", "actions": [ACTION]},
                {"id": "coven.automations", "actions": actions},
            ]}))
            .unwrap()
        };
        assert!(advertises_preview(
            200,
            &catalog(json!(["coven.automations.explain.v1", ACTION]))
        ));
        // An older daemon: the action is absent, or only another capability names it.
        assert!(!advertises_preview(
            200,
            &catalog(json!(["coven.automations.explain.v1"]))
        ));
        assert!(!advertises_preview(404, &catalog(json!([ACTION]))));
        assert!(!advertises_preview(200, b"not json"));
        // The real catalog advertises it.
        let real = serde_json::to_vec(&crate::control_plane::capabilities()).unwrap();
        assert!(advertises_preview(200, &real));
    }

    #[test]
    fn a_catalog_with_actions_this_client_does_not_know_still_negotiates() {
        // A newer daemon may advertise actions, capabilities and fields this
        // client has never heard of. They must not hide the preview, and must
        // not make an absent preview look present.
        let newer = |actions: Value| {
            serde_json::to_vec(&json!({
                "catalogVersion": 99,
                "capabilities": [
                    {"id": "coven.unknown", "actions": ["coven.unknown.v1"], "extra": true},
                    {"id": "coven.automations", "actions": actions, "futureField": {"nested": 1}},
                ],
            }))
            .unwrap()
        };
        assert!(advertises_preview(
            200,
            &newer(json!(["coven.automations.future.v9", ACTION, 42]))
        ));
        assert!(!advertises_preview(
            200,
            &newer(json!(["coven.automations.future.v9", 42]))
        ));
    }

    #[test]
    fn only_typed_preview_refusals_get_their_own_message() {
        let body = |action: &str, code: &str| {
            serde_json::to_vec(
                &json!({"action": action, "error": {"code": code, "message": "PRIVATE"}}),
            )
            .unwrap()
        };
        assert_eq!(
            known_refusal(404, &body(ACTION, "NOT_FOUND")),
            Some("automation routine was not found")
        );
        assert_eq!(
            known_refusal(410, &body(ACTION, "GONE_TOMBSTONED")),
            Some("automation routine is tombstoned")
        );
        assert!(known_refusal(400, &body(ACTION, "VALIDATION_FAILED"))
            .unwrap()
            .contains("--from"));
        for (status, refusal) in [
            (404, body("coven.automations.explain.v1", "NOT_FOUND")),
            (500, body(ACTION, "INTERNAL")),
            (403, body(ACTION, "AUTHORITY_REQUIRED")),
            (404, b"PRIVATE".to_vec()),
        ] {
            assert_eq!(known_refusal(status, &refusal), None, "{status}");
        }
    }

    #[test]
    fn projection_accepts_only_the_preview_it_asked_for() {
        let request = request(&args(), now()).unwrap();
        let good = answer(json!([
            slot_row("2027-01-04T09:00:00.000Z", "would_plan"),
            {"automationId": "daily", "revision": 1, "slot": "2027-01-05T09:00:00.000Z",
             "localSlot": "2027-01-05T09:00:00+00:00", "disposition": "already_planned",
             "occurrenceId": "daily-1798189200000", "occurrenceRevision": 1},
        ]));
        assert_eq!(project(&good, &request).unwrap().rows.len(), 2);
        let skipped = answer(
            json!([{"automationId": "daily", "revision": 3, "disposition": "skipped_not_active"}]),
        );
        assert_eq!(project(&skipped, &request).unwrap().rows.len(), 1);

        let forged = |pointer: &str, value: Value| {
            let mut response = good.clone();
            let (parent, field) = pointer.rsplit_once('/').unwrap();
            response.pointer_mut(parent).unwrap()[field] = value;
            response
        };
        for response in [
            forged("/status", json!("rejected")),
            forged("/event/action", json!("coven.automations.explain.v1")),
            forged(
                "/event/payload/preview/from",
                json!("2027-01-03T00:00:00.000Z"),
            ),
            forged("/event/payload/preview/rows/0/automationId", json!("other")),
            forged(
                "/event/payload/preview/rows/0/slot",
                json!("2027-01-07T09:00:00.000Z"),
            ),
            forged(
                "/event/payload/preview/rows/0/localSlot",
                json!("\u{1b}[2J"),
            ),
            forged(
                "/event/payload/preview/rows/0/disposition",
                json!("will_run"),
            ),
            forged(
                "/event/payload/preview/rows/0/disposition",
                json!("skipped_quarantined"),
            ),
            forged("/event/payload/preview/rows/1/occurrenceId", Value::Null),
            forged("/event/payload/preview/rows/0/revision", json!(-1)),
            forged("/event/payload/preview/rows/0/prompt", json!("PRIVATE")),
        ] {
            assert!(project(&response, &request).is_err(), "{response}");
        }
    }

    #[test]
    fn text_lists_rows_in_slot_order_and_json_carries_only_the_dto() {
        let request =
            json!({"action": ACTION, "from": "2027-01-04T00:00:00Z", "to": "2027-01-06T00:00:00Z"});
        let mut response = answer(json!([
            {"automationId": "b", "revision": 1, "slot": "2027-01-04T09:00:00.000Z",
             "localSlot": "2027-01-04T04:00:00-05:00", "disposition": "would_plan"},
            {"automationId": "a", "revision": 1, "slot": "2027-01-05T09:00:00.000Z",
             "localSlot": "2027-01-05T09:00:00+00:00", "disposition": "misfire_latest_only"},
            {"automationId": "c", "revision": 2, "disposition": "skipped_quarantined"},
        ]));
        response["event"]["payload"]["preview"]["truncated"] = json!(true);
        let preview = project(&response, &request).unwrap();
        assert_eq!(
            render(&preview, false).unwrap(),
            "Schedule preview (owner-local, read-only)\n\
             Window 2027-01-04T00:00:00.000Z to 2027-01-06T00:00:00.000Z, observed at \
             2027-01-04T00:00:00.000Z.\n\
             Overlap and admission are decided when each slot arrives.\n\
             c  skipped_quarantined\n\
             2027-01-04T09:00:00.000Z  2027-01-04T04:00:00-05:00  b  would_plan\n\
             2027-01-05T09:00:00.000Z  2027-01-05T09:00:00+00:00  a  misfire_latest_only\n\
             More rows exist; raise --limit or narrow the window.\n"
        );
        let json: Value = serde_json::from_str(&render(&preview, true).unwrap()).unwrap();
        assert_eq!(json["schemaVersion"], "coven.automations.inspection.v1");
        assert_eq!(
            json["preview"]["rows"][2],
            json!({"automationId": "c", "revision": 2, "disposition": "skipped_quarantined"})
        );
        assert_eq!(json["preview"]["truncated"], true);
    }
}
