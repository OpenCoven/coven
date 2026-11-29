//! Owner-local Project registry operations.

use std::path::{Path, PathBuf};

use anyhow::Result;
use coven_client::projects::ProjectRef;
use rusqlite::Connection;
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::api_response::{api_error, json_response, ApiResponse};
use crate::projects::{self, ProjectError};

/// The daemon's owner management command uses this internal IPC contract.
#[derive(Debug, Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum ProjectMutation {
    Create {
        display_name: String,
        root: PathBuf,
    },
    Rename {
        project_id: String,
        display_name: String,
    },
    Bind {
        project_id: String,
        root: PathBuf,
    },
    Relocate {
        project_id: String,
        workspace_id: String,
        root: PathBuf,
    },
    Associate {
        project_id: String,
        reference: ProjectRef,
    },
}

pub(crate) fn handle(
    method: &str,
    route: &str,
    query: Option<&str>,
    body: Option<&str>,
    home: &Path,
) -> Result<ApiResponse> {
    let path = crate::api::store_path(home);
    const MANAGE: &str = "/internal/projects/manage";
    match (method, route) {
        ("POST", MANAGE) if query.is_none() => {
            let change = match parse_body::<ProjectMutation>(body) {
                Ok(change) => change,
                Err(message) => return api_error(400, "invalid_request", &message, None),
            };
            response(manage(&path, change))
        }
        ("GET", "/projects") => {
            let (limit, cursor) = match list_parameters(query) {
                Ok(parameters) => parameters,
                Err(message) => return api_error(400, "invalid_request", message, None),
            };
            response(read(&path).and_then(|conn| projects::list(&conn, limit, cursor)))
        }
        ("POST", "/projects/lookup") if query.is_none() => {
            let reference = match parse_body::<ProjectRef>(body) {
                Ok(reference) => reference,
                Err(message) => return api_error(400, "invalid_request", &message, None),
            };
            response(read(&path).and_then(|conn| {
                projects::resolve_ref(&conn, &reference.source, &reference.reference)
            }))
        }
        ("GET", route) if query.is_none() && route != "/projects/lookup" => {
            match route.strip_prefix("/projects/") {
                Some(id) if !id.is_empty() && !id.contains('/') => {
                    response(read(&path).and_then(|conn| projects::get(&conn, id)))
                }
                _ => api_error(404, "not_found", "Unknown Project route.", None),
            }
        }
        ("POST", MANAGE | "/projects/lookup") => api_error(
            400,
            "invalid_request",
            "Unexpected query on Project operation.",
            None,
        ),
        (_, MANAGE | "/projects" | "/projects/lookup") => api_error(
            405,
            "method_not_allowed",
            "Unsupported method for this Project operation.",
            None,
        ),
        _ => api_error(404, "not_found", "Unknown Project route.", None),
    }
}

fn read(path: &Path) -> Result<Connection, ProjectError> {
    crate::store::open_existing_store_read_only(path)
        .map_err(ProjectError::Store)?
        .ok_or_else(|| ProjectError::Store(anyhow::anyhow!("Project registry is unavailable")))
}

fn manage(
    path: &Path,
    change: ProjectMutation,
) -> Result<coven_client::projects::ProjectRecord, ProjectError> {
    let conn = crate::store::open_initialized_store(path).map_err(ProjectError::Store)?;
    conn.pragma_update(None, "synchronous", "FULL")?;
    match change {
        ProjectMutation::Create { display_name, root } => {
            projects::create(&conn, &display_name, &root)
        }
        ProjectMutation::Rename {
            project_id,
            display_name,
        } => projects::rename(&conn, &project_id, &display_name),
        ProjectMutation::Bind { project_id, root } => projects::bind(&conn, &project_id, &root),
        ProjectMutation::Relocate {
            project_id,
            workspace_id,
            root,
        } => projects::relocate(&conn, &project_id, &workspace_id, &root),
        ProjectMutation::Associate {
            project_id,
            reference,
        } => projects::associate(&conn, &project_id, &reference.source, &reference.reference),
    }
}

fn list_parameters(query: Option<&str>) -> Result<(usize, Option<&str>), &'static str> {
    let mut limit = None;
    let mut cursor = None;
    if let Some(query) = query {
        for field in query.split('&') {
            match field.split_once('=') {
                Some(("cursor", value)) if cursor.is_none() && !value.is_empty() => {
                    cursor = Some(value)
                }
                Some(("limit", value)) if limit.is_none() => {
                    limit = Some(value.parse().map_err(|_| "Invalid Project page limit.")?)
                }
                _ => return Err("Invalid or repeated Project page parameter."),
            }
        }
    }
    Ok((limit.unwrap_or(50), cursor))
}

fn parse_body<T: DeserializeOwned>(body: Option<&str>) -> Result<T, String> {
    let text = body.ok_or_else(|| "A JSON body is required.".to_owned())?;
    serde_json::from_str(text).map_err(|error| error.to_string())
}

fn response<T: Serialize>(result: Result<T, ProjectError>) -> Result<ApiResponse> {
    match result {
        Ok(value) => json_response(200, &value),
        Err(ProjectError::NotFound) => api_error(
            404,
            "project_not_found",
            "The Project or enrollment does not exist.",
            None,
        ),
        Err(ProjectError::Invalid(reason)) => api_error(400, "invalid_request", reason, None),
        Err(ProjectError::Conflict(reason)) => api_error(409, "project_conflict", reason, None),
        Err(ProjectError::Store(_)) => api_error(
            503,
            "project_store_unavailable",
            "The daemon could not read or update the Project registry.",
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        handle_request_with_runtime_and_authority, NoopSessionRuntime, RequestAuthority,
    };
    use serde_json::Value;

    #[test]
    fn tcp_cannot_read_or_change_projects_even_with_invalid_input() -> Result<()> {
        let home = tempfile::tempdir()?;
        for (method, route) in [
            ("GET", "projects"),
            ("GET", "projects/unknown"),
            ("POST", "projects/lookup"),
            ("POST", "internal/projects/manage"),
        ] {
            let response = handle_request_with_runtime_and_authority(
                method,
                &format!("/api/v1/{route}"),
                home.path(),
                None,
                Some("!"),
                &NoopSessionRuntime,
                RequestAuthority::Tcp,
            )?;
            assert_eq!(response.status, 403, "{route}: {}", response.body);
            assert_eq!(
                serde_json::from_str::<Value>(&response.body)?["error"]["code"],
                "owner_local_required"
            );
        }
        assert!(!crate::api::store_path(home.path()).exists());
        Ok(())
    }

    #[test]
    fn unavailable_registry_is_distinct_from_an_unmapped_ref() -> Result<()> {
        let home = tempfile::tempdir()?;
        let lookup = || {
            handle(
                "POST",
                "/projects/lookup",
                None,
                Some(r#"{"source":"cave","ref":"pilot-id"}"#),
                home.path(),
            )
        };
        let response = lookup()?;
        assert_eq!(response.status, 503);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["error"]["code"],
            "project_store_unavailable"
        );
        crate::store::open_store(&crate::api::store_path(home.path()))?;
        let response = lookup()?;
        assert_eq!(response.status, 200);
        assert_eq!(serde_json::from_str::<Value>(&response.body)?, Value::Null);
        Ok(())
    }
}
