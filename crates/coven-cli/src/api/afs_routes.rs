use super::*;

// ---- AFS routes ---------------------------------------------------------
//
// `afs.session.*`, `afs.timeline`, and `afs.mount` from
// `specs/coven-agent-fs/DESIGN.md` section 3.2, mapped onto the daemon's REST
// idiom. Same-user local IPC only: like session handoff, these must never be
// proxied to a remote listener.

pub(super) fn afs_failure(error: crate::afs::AfsError) -> Result<ApiResponse> {
    let (status, code, message) = error.parts();
    api_error(status, code, &message, None)
}

/// Split `/afs/sessions/<id>[/<action>]`.
pub(super) fn afs_target(path: &str) -> Option<(String, Option<String>)> {
    let rest = path.strip_prefix("/afs/sessions/")?;
    let rest = rest.trim_end_matches('/');
    if rest.is_empty() {
        return None;
    }
    match rest.split_once('/') {
        Some((id, action)) if !id.is_empty() && !action.is_empty() => {
            Some((id.to_string(), Some(action.to_string())))
        }
        Some(_) => None,
        None => Some((rest.to_string(), None)),
    }
}

pub(super) fn afs_create(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return api_error(400, "invalid_request", "Malformed request body.", None),
    };
    let request: crate::afs::CreateRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("Invalid AFS session request: {error}"),
                None,
            )
        }
    };
    if request.project_root.trim().is_empty() {
        return api_error(400, "invalid_request", "projectRoot is required.", None);
    }
    match crate::afs::AfsStore::new(coven_home).create(&request) {
        Ok(view) => json_response(201, &view),
        Err(error) => afs_failure(error),
    }
}

pub(super) fn afs_list(coven_home: &Path) -> Result<ApiResponse> {
    match crate::afs::AfsStore::new(coven_home).list() {
        Ok(sessions) => json_response(200, &json!({ "sessions": sessions })),
        Err(error) => afs_failure(error),
    }
}

pub(super) fn afs_read(coven_home: &Path, path: &str, query: Option<&str>) -> Result<ApiResponse> {
    let Some((id, action)) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let store = crate::afs::AfsStore::new(coven_home);
    match action.as_deref() {
        None => match store.get(&id) {
            Ok(view) => json_response(200, &view),
            Err(error) => afs_failure(error),
        },
        Some("diff") => match query.and_then(|q| decoded_query_param(q, "path")) {
            Some(path) => match store.file_diff(&id, &path) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            },
            None => match store.diff(&id) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            },
        },
        Some("timeline") => {
            let since = query
                .and_then(|q| query_param(q, "since"))
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            let limit = match query
                .and_then(|q| query_param(q, "limit"))
                .map(|value| value.parse::<usize>())
            {
                Some(Ok(limit)) if (1..=1000).contains(&limit) => limit,
                Some(_) => {
                    return api_error(
                        400,
                        "invalid_request",
                        "limit must be between 1 and 1000.",
                        None,
                    )
                }
                None => 100,
            };
            match store.timeline(&id, since, limit) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        Some(_) => api_error(404, "not_found", "Route not found.", None),
    }
}

pub(super) fn afs_write(coven_home: &Path, path: &str, body: Option<&str>) -> Result<ApiResponse> {
    let Some((id, Some(action))) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(_) => return api_error(400, "invalid_request", "Malformed request body.", None),
    };
    let store = crate::afs::AfsStore::new(coven_home);
    match action.as_str() {
        "join" => {
            let actor = coven_afs::Actor {
                afs_session_id: Some(id.clone()),
                coven_session_id: payload
                    .get("sessionId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                familiar_id: payload
                    .get("familiarId")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                issue_ref: payload
                    .get("issueRef")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned),
                turn: payload.get("turn").and_then(|value| value.as_i64()),
                tool_call_id: None,
            };
            match store.join(&id, &actor) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        "discard" => {
            let confirm = payload
                .get("confirm")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            let retain_audit = payload
                .get("retainAudit")
                .and_then(|value| value.as_bool())
                .unwrap_or(false);
            match store.discard(&id, confirm, retain_audit) {
                Ok(()) => json_response(200, &json!({ "id": id, "discarded": true })),
                Err(error) => afs_failure(error),
            }
        }
        "commit" => {
            let request: crate::afs::CommitRequest = match serde_json::from_value(payload) {
                Ok(request) => request,
                Err(error) => {
                    return api_error(
                        400,
                        "invalid_request",
                        &format!("Invalid AFS commit request: {error}"),
                        None,
                    )
                }
            };
            // A dry run answers "would this commit land, and if not why" with
            // no side effects at all, so a client can preview before asking an
            // operator to confirm.
            if request.dry_run {
                return match store.commit_dry_run(&id, &request) {
                    Ok(view) => json_response(200, &view),
                    Err(error) => afs_failure(error),
                };
            }
            match store.commit(&id, &request) {
                Ok(view) => json_response(200, &view),
                Err(error) => afs_failure(error),
            }
        }
        "mount" => match store.mount(&id) {
            Ok(view) => json_response(200, &view),
            Err(error) => afs_failure(error),
        },
        _ => api_error(404, "not_found", "Route not found.", None),
    }
}

/// `DELETE /afs/sessions/:id/mount` — unmount.
///
/// Only `mount` accepts DELETE. `discard` is a POST even though it destroys a
/// delta (DESIGN.md §3.2), so there is no other destructive verb to route here.
pub(super) fn afs_delete(coven_home: &Path, path: &str) -> Result<ApiResponse> {
    let Some((id, Some(action))) = afs_target(path) else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    if action != "mount" {
        return api_error(404, "not_found", "Route not found.", None);
    }
    let store = crate::afs::AfsStore::new(coven_home);
    match store.unmount(&id) {
        Ok(was_mounted) => json_response(
            200,
            &json!({ "id": id, "mounted": false, "unmounted": was_mounted }),
        ),
        Err(error) => afs_failure(error),
    }
}
