//! Owner-only O4 routes. Pins remain outside runtime and event payloads.
use std::{path::Path, time::Instant};

use serde_json::{json, Value};

use super::{
    canonical_uuid, parse_query_body, parse_resolution_body, parse_unique_value, store,
    ResolutionError, CONTRACT,
};
use crate::{
    api::{ApiResponse, SessionRuntime},
    request_authority::RequestAuthority,
};

pub fn error_response(error: ResolutionError) -> anyhow::Result<ApiResponse> {
    crate::api::json_response(
        error.status(),
        &json!({"ok":false,"error":{
            "code":error.code(),"message":error.message(),"details":error.details()
        }}),
    )
}

fn from_internal(error: anyhow::Error) -> ResolutionError {
    if let Some(error) = error.downcast_ref::<ResolutionError>() {
        return *error;
    }
    if error
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(|error| {
            matches!(
                error.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            )
        })
    {
        ResolutionError::Busy
    } else {
        ResolutionError::Store
    }
}

fn require_ready(runtime: &dyn SessionRuntime) -> Result<(), ResolutionError> {
    runtime
        .adoption_resolution_health()
        .filter(|ready| ready.valid())
        .map(|_| ())
        .ok_or(ResolutionError::AuthorityLost)
}

pub fn dispatch(
    method: &str,
    route: &str,
    home: &Path,
    raw_body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
    deadline: Instant,
) -> Option<anyhow::Result<ApiResponse>> {
    let input = route
        .strip_prefix("/adoption-resolution/sessions/")
        .and_then(|suffix| suffix.strip_suffix("/adopted-input"))
        .filter(|id| !id.contains('/'));
    if method != "POST"
        || !(matches!(
            route,
            "/adoption-resolution/lookup"
                | "/adoption-resolution/return-or-fence"
                | "/adoption-resolution/query"
                | "/adoption-resolution/adopted-sessions"
        ) || input.is_some())
    {
        return None;
    }
    // Runs before the general context-admission parser and before any store access.
    if !authority.allows_adoption_resolution() {
        return Some(error_response(ResolutionError::Forbidden));
    }
    let result = (|| -> Result<ApiResponse, ResolutionError> {
        let raw = raw_body.ok_or(ResolutionError::Invalid("body"))?;
        match route {
            "/adoption-resolution/lookup" => {
                let request = parse_resolution_body(raw)?;
                require_ready(runtime)?;
                let data = store::lookup(home, &request)?;
                crate::api::json_response(200, &json!({"ok":true,"data":data}))
                    .map_err(from_internal)
            }
            "/adoption-resolution/return-or-fence" => {
                let request = parse_resolution_body(raw)?;
                require_ready(runtime)?;
                let data = store::return_or_fence(home, &request, deadline)?;
                #[cfg(all(test, unix))]
                crate::adoption_resolution::faults::pause(
                    crate::adoption_resolution::faults::FaultBoundary::AfterFenceCommitBeforeReply,
                );
                crate::api::json_response(200, &json!({"ok":true,"data":data}))
                    .map_err(from_internal)
            }
            "/adoption-resolution/query" => {
                let request = parse_query_body(raw)?;
                require_ready(runtime)?;
                let data = store::query_home(home, &request)?;
                crate::api::json_response(200, &json!({"ok":true,"data":data}))
                    .map_err(from_internal)
            }
            _ => execute(home, raw, input, runtime, authority, deadline),
        }
    })();
    Some(match result {
        Ok(response) => Ok(response),
        Err(error) => error_response(error),
    })
}

fn execute(
    home: &Path,
    raw: &str,
    input: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
    deadline: Instant,
) -> Result<ApiResponse, ResolutionError> {
    let mut value = parse_unique_value(raw)?;
    let object = value
        .as_object_mut()
        .ok_or(ResolutionError::Invalid("body"))?;
    if object.contains_key("contextAdmission") {
        return Err(ResolutionError::Invalid("contextAdmission"));
    }
    let pin = object
        .remove("expectedAuthorityId")
        .and_then(|value| value.as_str().map(str::to_owned))
        .filter(|pin| canonical_uuid(pin))
        .ok_or(ResolutionError::Invalid("expectedAuthorityId"))?;
    let operation = if input.is_some() { "input" } else { "launch" };
    if let Some(id) = input {
        if !canonical_uuid(id) {
            return Err(ResolutionError::Invalid("sessionId"));
        }
        if !value.get("data").is_some_and(Value::is_string) {
            return Err(ResolutionError::Invalid("data"));
        }
    } else {
        crate::api::validate_adopted_launch_structure(&value)
            .map_err(|_| ResolutionError::Invalid("body"))?;
    }
    let proof=parse_resolution_body(&json!({"contract":CONTRACT,"expectedAuthorityId":pin,"operation":operation,"sessionId":input,"executionBinding":value.get("executionBinding"),"requestAdoption":value.get("requestAdoption")}).to_string())?;
    require_ready(runtime)?;
    // Validates the original saved authority before replay or mutable admission.
    // Retained evidence also repeats its acknowledgement durability barrier.
    store::lookup(home, &proof)?;
    let body = value.to_string();
    let response = if let Some(id) = input {
        crate::api::record_adopted_input(home, id, Some(&body), runtime, Some(&pin), Some(deadline))
    } else {
        crate::api::launch_adopted_session(
            home,
            Some(&body),
            runtime,
            authority,
            Some(&pin),
            Some(deadline),
        )
    }
    .map_err(from_internal)?;
    execution_response(response)
}

fn execution_response(response: ApiResponse) -> Result<ApiResponse, ResolutionError> {
    if response.status < 400 {
        return Ok(response);
    }
    let body: Value = serde_json::from_str(&response.body).map_err(|_| ResolutionError::Store)?;
    let code = body["error"]["code"]
        .as_str()
        .ok_or(ResolutionError::Store)?;
    let field = body["error"]["details"]["fields"][0].as_str();
    if code == "request_adoption_conflict" {
        return Err(ResolutionError::Conflict(match field {
            Some("executionBinding.attemptId") => "executionBinding.attemptId",
            _ => "requestAdoption.key",
        }));
    }
    let message = match code {
        "adoption_resolution_authority_lost" => return Err(ResolutionError::AuthorityLost),
        "adoption_resolution_busy" => return Err(ResolutionError::Busy),
        "request_adoption_fenced" => return Err(ResolutionError::Fenced),
        "session_not_found" => return Err(ResolutionError::Unknown),
        "execution_binding_expired" => "Execution binding has expired.",
        "execution_binding_mismatch" => "Execution binding does not match the stored session.",
        "execution_binding_invalid" => "Execution binding is invalid.",
        "execution_binding_required" => "Bound operation requires a complete executionBinding.",
        "session_not_live" => "Session runtime is not live.",
        "session_handoff_active" => "Session input is fenced by a committed handoff takeover.",
        "unknown_familiar" => "Familiar was not found.",
        "familiar_lookup_failed" => "Familiar lookup failed.",
        "maintenance_locked" => "Session launch is blocked by maintenance.",
        "maintenance_state_invalid" => "Session maintenance state is invalid.",
        "maintenance_gate_unavailable" => "Session maintenance admission is unavailable.",
        "project_root_reserved" => "Project root is held by a dispatched session.",
        "input_too_large" => "Input payload exceeds the daemon event writer capacity.",
        "event_preflight_failed" => "Input event capacity could not be checked.",
        "launch_failed"
        | "launch_publication_failed"
        | "send_input_failed"
        | "input_coordination_failed"
        | "event_persistence_failed"
        | "input_lease_release_failed" => "Adopted execution could not be completed.",
        "invalid_request" | "request_adoption_invalid" | "request_adoption_required" => {
            return Err(ResolutionError::Invalid("body"))
        }
        _ => return Err(ResolutionError::Store),
    };
    // Only closed, static paths and the established post-adoption marker pass
    // through legacy responses. Session ids, paths and runtime error chains do not.
    const FIELDS: &[&str] = &[
        "executionBinding",
        "executionBinding.contract",
        "executionBinding.principalRef",
        "executionBinding.familiarId",
        "executionBinding.familiarSnapshotDigest",
        "executionBinding.projectDigest",
        "executionBinding.graphId",
        "executionBinding.nodeId",
        "executionBinding.attemptId",
        "executionBinding.requestDigest",
        "executionBinding.policyRevision",
        "executionBinding.expiresAt",
        "executionBinding.parent",
        "executionBinding.delegationDigest",
        "parent.sessionId",
        "parent.graphId",
        "parent.nodeId",
        "parent.attemptId",
        "callerFamiliarId",
        "familiarId",
    ];
    let details = if body["error"]["details"]["adopted"] == json!(true) {
        json!({"adopted":true,"delivery":"not_asserted"})
    } else if let Some(field) = field.filter(|field| FIELDS.contains(field)) {
        json!({"fields":[field]})
    } else {
        Value::Null
    };
    crate::api::json_response(
        response.status,
        &json!({"ok":false,"error":{"code":code,"message":message,"details":details}}),
    )
    .map_err(from_internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_held_by_a_dispatch_stays_a_conflict_without_naming_the_holder() -> anyhow::Result<()>
    {
        let response = crate::api::json_response(
            409,
            &json!({"error":{"code":"project_root_reserved","message":"hidden-sentinel-path",
            "details":{"sessionId":"hidden-sentinel-session","requestId":"hidden-sentinel-request"}}}),
        )?;
        let normalized = execution_response(response)?;
        assert_eq!(normalized.status, 409);
        let body: Value = serde_json::from_str(&normalized.body)?;
        assert_eq!(body["error"]["code"], "project_root_reserved");
        assert_eq!(body["error"]["details"], Value::Null);
        assert!(!normalized.body.contains("hidden-sentinel"));
        Ok(())
    }

    #[test]
    fn existing_admission_classes_survive_without_hidden_details_or_error_chains(
    ) -> anyhow::Result<()> {
        for (status, code) in [
            (400, "unknown_familiar"),
            (500, "familiar_lookup_failed"),
            (423, "maintenance_locked"),
            (423, "maintenance_state_invalid"),
            (423, "maintenance_gate_unavailable"),
            (413, "input_too_large"),
            (500, "event_preflight_failed"),
            (409, "session_handoff_active"),
        ] {
            let response = crate::api::json_response(
                status,
                &json!({"error":{"code":code,"message":"hidden-sentinel-path",
                "details":{"owner":"hidden-sentinel-owner","sessionId":"hidden-sentinel-session"}}}),
            )?;
            let normalized = execution_response(response)?;
            assert_eq!(normalized.status, status);
            let body: Value = serde_json::from_str(&normalized.body)?;
            assert_eq!(body["error"]["code"], code);
            assert!(body["error"]["details"].is_null());
            assert!(!normalized.body.contains("hidden-sentinel"));
        }
        Ok(())
    }
}
