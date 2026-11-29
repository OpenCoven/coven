//! Version 1 owner-local Project registry DTOs.

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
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
