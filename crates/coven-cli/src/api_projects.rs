//! Owner-local Project registry operations.

use std::path::{Path, PathBuf};

use anyhow::Result;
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
        reference: Reference,
    },
}

const MANAGE: &str = "/internal/projects/manage";

pub(crate) fn handle(
    method: &str,
    route: &str,
    query: Option<&str>,
    body: Option<&str>,
    home: &Path,
) -> Result<ApiResponse> {
    let path = crate::api::store_path(home);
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
            let reference = match parse_body::<Reference>(body) {
                Ok(reference) => reference,
                Err(message) => return api_error(400, "invalid_request", &message, None),
            };
            response(read(&path).and_then(|conn| {
                projects::resolve_ref(&conn, &reference.source, &reference.reference)
            }))
        }
        ("GET", route) if project_id(route).is_some() && query.is_none() => {
            let id = project_id(route).unwrap_or_default();
            response(read(&path).and_then(|conn| projects::get(&conn, id)))
        }
        ("POST", MANAGE | "/projects/lookup") => unexpected_query(),
        ("GET", route) if project_id(route).is_some() => unexpected_query(),
        (_, MANAGE | "/projects" | "/projects/lookup") => unsupported_method(),
        (_, route) if project_id(route).is_some() => unsupported_method(),
        _ => api_error(404, "not_found", "Unknown Project route.", None),
    }
}

/// The identifier segment of `/projects/{id}`, for a route that names one
/// Project. The fixed operations beside it are not identifiers.
fn project_id(route: &str) -> Option<&str> {
    route
        .strip_prefix("/projects/")
        .filter(|id| !id.is_empty() && !id.contains('/') && *id != "lookup")
}

fn unexpected_query() -> Result<ApiResponse> {
    api_error(
        400,
        "invalid_request",
        "Unexpected query on Project operation.",
        None,
    )
}

fn unsupported_method() -> Result<ApiResponse> {
    api_error(
        405,
        "method_not_allowed",
        "Unsupported method for this Project operation.",
        None,
    )
}

/// A reference as a request names it. A request is strict about its fields;
/// the client's reading of a record is not, so a later daemon can add to one.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Reference {
    pub source: String,
    #[serde(rename = "ref")]
    pub reference: String,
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

    /// The status and error code of one owner-local request.
    fn answer(
        home: &Path,
        method: &str,
        route: &str,
        query: Option<&str>,
        body: Option<&str>,
    ) -> (u16, Value) {
        let response = handle(method, route, query, body, home).unwrap();
        let body: Value = serde_json::from_str(&response.body).unwrap();
        (response.status, body["error"]["code"].clone())
    }

    #[test]
    fn each_refusal_has_one_status_whatever_the_route_or_method() -> Result<()> {
        let home = tempfile::tempdir()?;
        let checkout = tempfile::tempdir()?;
        let conn = crate::store::open_store(&crate::api::store_path(home.path()))?;
        let project = projects::create(&conn, "Coven", checkout.path()).unwrap();
        let one = format!("/projects/{}", project.project_id);
        let unknown = "/projects/project:00000000-0000-4000-8000-000000000000";
        let lookup = r#"{"source":"cave","ref":"pilot-id"}"#;
        let bad = |code: &str| serde_json::json!(code);
        for (method, route, query, body, expected) in [
            // A route that exists, asked the wrong way.
            ("GET", MANAGE, None, None, (405, bad("method_not_allowed"))),
            (
                "GET",
                MANAGE,
                Some("x=1"),
                None,
                (405, bad("method_not_allowed")),
            ),
            (
                "GET",
                "/projects/lookup",
                None,
                None,
                (405, bad("method_not_allowed")),
            ),
            (
                "PUT",
                "/projects",
                None,
                None,
                (405, bad("method_not_allowed")),
            ),
            (
                "POST",
                one.as_str(),
                None,
                None,
                (405, bad("method_not_allowed")),
            ),
            (
                "DELETE",
                one.as_str(),
                None,
                None,
                (405, bad("method_not_allowed")),
            ),
            // A query where none is defined.
            (
                "GET",
                one.as_str(),
                Some("x=1"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "POST",
                "/projects/lookup",
                Some("x=1"),
                Some(lookup),
                (400, bad("invalid_request")),
            ),
            (
                "POST",
                MANAGE,
                Some("x=1"),
                Some("{}"),
                (400, bad("invalid_request")),
            ),
            // A malformed identifier is not an unknown Project.
            (
                "GET",
                "/projects/unknown",
                None,
                None,
                (400, bad("invalid_request")),
            ),
            ("GET", unknown, None, None, (404, bad("project_not_found"))),
            // No such route.
            ("GET", "/projects/a/b", None, None, (404, bad("not_found"))),
            ("GET", "/projects/", None, None, (404, bad("not_found"))),
            // List parameters.
            (
                "GET",
                "/projects",
                Some("limit=0"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("limit=101"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("limit=abc"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("limit=1&limit=2"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("cursor="),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("cursor=unknown"),
                None,
                (400, bad("invalid_request")),
            ),
            (
                "GET",
                "/projects",
                Some("other=1"),
                None,
                (400, bad("invalid_request")),
            ),
            // Bodies.
            (
                "POST",
                "/projects/lookup",
                None,
                None,
                (400, bad("invalid_request")),
            ),
            (
                "POST",
                "/projects/lookup",
                None,
                Some(r#"{"source":"cave","ref":"x","more":1}"#),
                (400, bad("invalid_request")),
            ),
            (
                "POST",
                MANAGE,
                None,
                Some(r#"{"action":"erase"}"#),
                (400, bad("invalid_request")),
            ),
        ] {
            assert_eq!(
                answer(home.path(), method, route, query, body),
                expected,
                "{method} {route} {query:?}"
            );
        }
        // The same folder again is a conflict, and none of the above changed anything.
        let again = serde_json::json!({
            "action": "create", "displayName": "Again", "root": checkout.path(),
        })
        .to_string();
        assert_eq!(
            answer(home.path(), "POST", MANAGE, None, Some(&again)),
            (409, bad("project_conflict"))
        );
        let response = handle("GET", &one, None, None, home.path())?;
        assert_eq!(response.status, 200);
        assert_eq!(
            serde_json::from_str::<coven_client::projects::ProjectRecord>(&response.body)?,
            project
        );
        let listed = handle("GET", "/projects", Some("limit=100"), None, home.path())?;
        assert_eq!(
            serde_json::from_str::<Value>(&listed.body)?["projects"]
                .as_array()
                .map(Vec::len),
            Some(1)
        );
        Ok(())
    }

    /// A refused root is described without repeating the path it was given.
    #[test]
    fn a_refused_root_is_not_echoed_in_the_error() -> Result<()> {
        let home = tempfile::tempdir()?;
        crate::store::open_store(&crate::api::store_path(home.path()))?;
        let missing = home.path().join("no-such-checkout");
        for root in [missing.as_path(), home.path(), Path::new("/")] {
            let body = serde_json::json!({
                "action": "create", "displayName": "Refused", "root": root,
            })
            .to_string();
            let response = handle("POST", MANAGE, None, Some(&body), home.path())?;
            assert_eq!(response.status, 400, "{}", response.body);
            assert!(
                !response.body.contains(home.path().to_str().unwrap()),
                "{}",
                response.body
            );
        }
        Ok(())
    }
}
