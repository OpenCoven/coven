//! Version 1 owner-local Project registry DTOs.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct ProjectRef {
    pub source: String,
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRoot {
    pub workspace_id: String,
    pub path: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRecord {
    pub schema_version: u32,
    pub project_id: String,
    pub display_name: String,
    pub roots: Vec<ProjectRoot>,
    pub refs: Vec<ProjectRef>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPage {
    pub projects: Vec<ProjectRecord>,
    pub next_cursor: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contract is additive: a later daemon may add fields anywhere in a
    /// record, and this client still reads the ones it knows.
    #[test]
    fn a_record_with_fields_this_client_does_not_know_still_reads() {
        let page: ProjectPage = serde_json::from_value(serde_json::json!({
            "projects": [{
                "schemaVersion": 1,
                "projectId": "project:00000000-0000-4000-8000-000000000000",
                "displayName": "Coven",
                "roots": [{
                    "workspaceId": "workspace:00000000-0000-4000-8000-000000000001",
                    "path": "/checkout",
                    "addedLater": true,
                }],
                "refs": [{ "source": "cave", "ref": "pilot-id", "addedLater": 1 }],
                "addedLater": {},
            }],
            "nextCursor": null,
            "addedLater": [],
        }))
        .unwrap();
        assert_eq!(
            page.projects[0].refs,
            [ProjectRef {
                source: "cave".into(),
                reference: "pilot-id".into(),
            }]
        );
    }
}
