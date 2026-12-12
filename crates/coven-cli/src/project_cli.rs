use crate::api_projects::ProjectMutation;
use anyhow::Result;
use clap::Subcommand;
use coven_client::projects::{ProjectRecord, ProjectRef};
use serde::Serialize;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Register a checkout in a new Project.
    Create {
        #[arg(long)]
        name: String,
        #[arg(long)]
        root: PathBuf,
    },
    /// List a page of Projects in ID order.
    List {
        #[arg(long, default_value_t = 50)]
        limit: u16,
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Show a Project by its daemon-issued ID.
    Get { project_id: String },
    /// Update a Project's display name.
    Rename { project_id: String, name: String },
    /// Explicitly enroll an additional checkout in this Project.
    Bind { project_id: String, root: PathBuf },
    /// Replace an enrollment after a move and retire its previous authorization.
    Relocate {
        project_id: String,
        workspace_id: String,
        root: PathBuf,
    },
    /// Associate a source-tagged Cave reference with an existing Project.
    Associate {
        project_id: String,
        source: String,
        reference: String,
    },
    /// Resolve an external reference, emitting null if it is unmapped.
    Lookup { source: String, reference: String },
}

pub(crate) fn run(command: Command) -> Result<()> {
    let mut client = crate::cli_daemon_client::connect(&crate::paths::coven_home_dir()?)?;
    let change = match command {
        Command::List { limit, cursor } => {
            return print(&client.list_projects(limit, cursor.as_deref())?)
        }
        Command::Get { project_id } => return print(&client.get_project(&project_id)?),
        Command::Lookup { source, reference } => {
            return print(&client.resolve_project(&ProjectRef { source, reference })?)
        }
        Command::Create { name, root } => ProjectMutation::Create {
            display_name: name,
            root: std::path::absolute(root)?,
        },
        Command::Rename { project_id, name } => ProjectMutation::Rename {
            project_id,
            display_name: name,
        },
        Command::Bind { project_id, root } => ProjectMutation::Bind {
            project_id,
            root: std::path::absolute(root)?,
        },
        Command::Relocate {
            project_id,
            workspace_id,
            root,
        } => ProjectMutation::Relocate {
            project_id,
            workspace_id,
            root: std::path::absolute(root)?,
        },
        Command::Associate {
            project_id,
            source,
            reference,
        } => ProjectMutation::Associate {
            project_id,
            reference: crate::api_projects::Reference { source, reference },
        },
    };
    if !client.health()?.capabilities.projects_v1 {
        return Err(coven_client::ClientError::CapabilityUnavailable {
            capability: "projectsV1",
        }
        .into());
    }
    let body = serde_json::to_value(change)?;
    let response = client.request_json("POST", "/api/v1/internal/projects/manage", Some(&body))?;
    print(&response.into_json::<ProjectRecord>()?)
}

fn print(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
