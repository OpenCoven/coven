//! Owner-only diagnostics. The wire response never contains a launch error.
use super::{
    typed_error, ErrorCode, MissionExecution, RoutineDefinition, AUTHORITY_UNAVAILABLE_REASON,
};
use rusqlite::{Connection, OptionalExtension};
use serde_json::json;

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct MissingHarness;
#[cfg(unix)]
impl std::fmt::Display for MissingHarness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("harness executable missing")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum Cause {
    HarnessMissing,
    HarnessUnsupported,
    KeyMissing,
    ScopesMissing,
    MachinePolicy,
    ProjectUnsupported,
    Unknown,
}

impl Cause {
    fn action(self) -> &'static str {
        match self {
            Self::HarnessMissing => "install_harness",
            Self::HarnessUnsupported => "select_admitted_build",
            Self::KeyMissing => "configure_provider",
            Self::ScopesMissing => "supply_read_scopes",
            Self::MachinePolicy => "review_machine_policy",
            Self::ProjectUnsupported => "choose_project",
            Self::Unknown => "inspect_store",
        }
    }

    fn reason(self) -> String {
        let code = serde_json::to_value(self).expect("unit variant");
        format!(
            "{AUTHORITY_UNAVAILABLE_REASON}: mission.v1/{}",
            code.as_str().expect("string variant")
        )
    }

    fn stored(reason: &str) -> Self {
        reason
            .strip_prefix(AUTHORITY_UNAVAILABLE_REASON)
            .and_then(|text| text.strip_prefix(": mission.v1/"))
            .and_then(|code| serde_json::from_value(json!(code)).ok())
            .unwrap_or(Self::Unknown)
    }
}

pub(super) fn preflight_reason(error: &anyhow::Error) -> String {
    #[cfg(unix)]
    {
        use crate::automations::scoped_read::admission::AdmissionError as A;
        if error.is::<MissingHarness>() {
            return Cause::HarnessMissing.reason();
        }
        if let Some(error) = error.downcast_ref::<A>() {
            return match error {
                A::KeyMissing => Cause::KeyMissing,
                A::BinaryNotAdmitted { .. } | A::VersionNotAdmitted { .. } => {
                    Cause::HarnessUnsupported
                }
                A::MachinePolicy(_) => Cause::MachinePolicy,
                A::ProjectUnsupported(_) => Cause::ProjectUnsupported,
                _ => Cause::Unknown,
            }
            .reason();
        }
    }
    let _ = error;
    Cause::Unknown.reason()
}

pub(super) fn before_dispatch(definition: &RoutineDefinition, empty: bool) -> Option<String> {
    if empty {
        return Some(Cause::ScopesMissing.reason());
    }
    let _ = definition;
    #[cfg(unix)]
    if let Some(path) = definition.cwd.as_deref() {
        if let Err(error) = crate::automations::scoped_read::admission::supported_project(
            std::path::Path::new(path),
            dirs_next::home_dir().as_deref(),
        ) {
            return Some(preflight_reason(&error.into()));
        }
    }
    None
}

pub(super) fn read(
    conn: &Connection,
    id: &str,
    principal: &str,
) -> Result<MissionExecution, String> {
    let row = conn
        .query_row(
            "SELECT o.state,o.failure_reason,o.id FROM automation_missions m
        JOIN automation_occurrences o ON o.id=m.occurrence_id
        WHERE m.mission_id=?1 AND m.principal_id=?2",
            [id, principal],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .map_err(|_| "mission inspection unavailable")?;
    let Some((state, reason, occurrence)) = row else {
        return Ok(MissionExecution::Rejected(typed_error(
            ErrorCode::NotFound,
            "No such mission.",
        )));
    };
    let mut payload = json!({"inspectionVersion":1,"missionId":id,"principalId":principal,"occurrenceId":occurrence});
    if state == "recovery_required" {
        super::fence::describe(conn, id, principal, &mut payload);
    }
    if state == "failed" {
        let cause = Cause::stored(reason.as_deref().unwrap_or_default());
        payload["cause"] = json!(cause);
        payload["action"] = json!(cause.action());
    }
    Ok(MissionExecution::Success {
        payload,
        replayed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_and_untrusted_messages_never_become_cause_codes() {
        for cause in [
            Cause::HarnessMissing,
            Cause::HarnessUnsupported,
            Cause::KeyMissing,
            Cause::ScopesMissing,
            Cause::MachinePolicy,
            Cause::ProjectUnsupported,
        ] {
            assert_eq!(Cause::stored(&cause.reason()), cause);
            assert_eq!(
                Cause::stored(&format!("{} /private", cause.reason())),
                Cause::Unknown
            );
        }
        for text in [
            "key_missing",
            "/private",
            "future",
            "machine_policy/harness_missing",
        ] {
            assert_eq!(
                Cause::stored(&format!("{AUTHORITY_UNAVAILABLE_REASON}: {text}")),
                Cause::Unknown
            );
            assert_eq!(
                preflight_reason(&anyhow::anyhow!(text.to_owned())),
                Cause::Unknown.reason()
            );
        }
    }
}
