//! `coven automations schedule --dry-run`: an owner-local, read-only view of
//! the daemon's `schedule.preview.v1` (coven#1908). Never opens the store or
//! starts a daemon, and never prints daemon error text.
#![allow(dead_code, unused_imports)] // Red stub: the tests land before the implementation.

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
    let _ = (args.from, as_json);
    bail!("the schedule preview is not implemented yet")
}

/// The request, checked with the daemon's own rules against this machine's
/// clock before anything is sent. The messages are this command's, not the
/// daemon's.
fn request(args: &Args<'_>, now: DateTime<Utc>) -> Result<Value> {
    let _ = (args, now);
    Ok(json!({}))
}

/// Whether the daemon's capability catalog lists the preview action under
/// `coven.automations`. An older daemon does not, and is never asked.
fn advertises_preview(status: u16, body: &[u8]) -> bool {
    let _ = (status, body);
    false
}

/// A typed refusal an operator can act on, recognized by status, code and
/// action together. Its message is still never shown.
fn known_refusal(status: u16, body: &[u8]) -> Option<&'static str> {
    let _ = (status, body);
    None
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
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|instant| instant.with_timezone(&Utc))
}

/// Accepts only the preview this command asked for, with the fields the
/// contract names: ids without controls, parseable times inside the window,
/// and slot fields exactly where a disposition describes a slot.
fn project(response: &Value, request: &Value) -> Result<PreviewDto> {
    let _ = (response, request);
    Err(anyhow!("the schedule preview response is invalid"))
}

/// Serializes only the checked DTO. The text form lists rows in slot order,
/// so routines that share a minute sit together.
fn render(preview: &PreviewDto, as_json: bool) -> Result<String> {
    let _ = (preview, as_json);
    Ok(String::new())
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
