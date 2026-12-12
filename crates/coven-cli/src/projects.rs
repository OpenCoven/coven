//! Daemon-minted Project identities, checkout enrollments and source-tagged aliases.
use std::{fmt, path::Path};

use coven_client::projects::{ProjectPage, ProjectRecord, ProjectRef, ProjectRoot};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use uuid::Uuid;

mod checkout;
#[cfg(all(test, unix))]
mod spawn_tests;
#[cfg(test)]
mod tests;

pub(crate) const SCHEMA_SQL: &str = include_str!("projects/schema.sql");
const MAX_ROOTS: usize = 32;
const MAX_ALIASES: usize = 64;

#[derive(Debug)]
pub(crate) enum ProjectError {
    Invalid(&'static str),
    NotFound,
    Conflict(&'static str),
    Store(anyhow::Error),
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) | Self::Conflict(reason) => f.write_str(reason),
            Self::NotFound => f.write_str("Project or active checkout enrollment not found"),
            Self::Store(error) => write!(f, "Project registry unavailable: {error}"),
        }
    }
}

impl std::error::Error for ProjectError {}

impl From<rusqlite::Error> for ProjectError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error.into())
    }
}

type Result<T> = std::result::Result<T, ProjectError>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedRoot {
    pub project_id: String,
    pub workspace_id: String,
    #[cfg(unix)]
    directory_identity: Vec<u8>,
}

#[cfg(unix)]
impl ResolvedRoot {
    pub(crate) fn matches_directory(&self, directory: &std::fs::File) -> Result<bool> {
        Ok(self.directory_identity == checkout::fingerprint(directory)?)
    }
}

fn validate_id(value: &str, prefix: &str) -> Result<()> {
    let valid = value.strip_prefix(prefix).is_some_and(|id| {
        id.len() == 36
            && Uuid::parse_str(id).is_ok_and(|uuid| {
                uuid.get_version() == Some(uuid::Version::Random)
                    && uuid.get_variant() == uuid::Variant::RFC4122
                    && uuid.hyphenated().to_string() == id
            })
    });
    if !valid {
        return Err(ProjectError::Invalid(
            "expected a namespaced Project or workspace UUID",
        ));
    }
    Ok(())
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.trim() == value
        && !value.chars().any(char::is_control)
}

fn validate_display_name(value: &str) -> Result<()> {
    if !valid_text(value, 128) {
        return Err(ProjectError::Invalid("display name must contain 1 to 128 UTF-8 bytes without control characters or surrounding whitespace"));
    }
    Ok(())
}

fn validate_ref(source: &str, reference: &str) -> Result<()> {
    match source {
        "coven" => validate_id(reference, "project:"),
        "cave" if valid_text(reference, 256) => Ok(()),
        "cave" => Err(ProjectError::Invalid("Cave reference must contain 1 to 256 UTF-8 bytes without control characters or surrounding whitespace")),
        _ => Err(ProjectError::Invalid("Project reference source must be coven or cave")),
    }
}

fn require_project(conn: &Connection, id: &str) -> Result<()> {
    validate_id(id, "project:")?;
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM projects WHERE project_id = ?1)",
        [id],
        |row| row.get::<_, bool>(0),
    )? {
        return Err(ProjectError::NotFound);
    }
    Ok(())
}

// Build the response in the same transaction as the mutation so concurrent
// writers cannot change the result between commit and reply.
fn write(
    conn: &Connection,
    id: &str,
    change: impl FnOnce(&Connection) -> Result<()>,
) -> Result<ProjectRecord> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    change(&tx)?;
    let record = read_record(&tx, id)?;
    tx.commit()?;
    Ok(record)
}

pub(crate) fn create(conn: &Connection, display_name: &str, root: &Path) -> Result<ProjectRecord> {
    validate_display_name(display_name)?;
    let checkout = checkout::Checkout::for_enrollment(conn, root)?;
    let id = format!("project:{}", Uuid::new_v4());
    write(conn, &id, |tx| {
        tx.execute(
            "INSERT INTO projects(project_id, schema_version, display_name) VALUES (?1, 1, ?2)",
            params![id, display_name],
        )?;
        enroll(tx, &id, &checkout)
    })
}

pub(crate) fn rename(
    conn: &Connection,
    project_id: &str,
    display_name: &str,
) -> Result<ProjectRecord> {
    validate_display_name(display_name)?;
    write(conn, project_id, |tx| {
        require_project(tx, project_id)?;
        tx.execute(
            "UPDATE projects SET display_name = ?2 WHERE project_id = ?1",
            params![project_id, display_name],
        )?;
        Ok(())
    })
}

pub(crate) fn bind(conn: &Connection, project_id: &str, root: &Path) -> Result<ProjectRecord> {
    let checkout = checkout::Checkout::for_enrollment(conn, root)?;
    write(conn, project_id, |tx| {
        require_project(tx, project_id)?;
        enroll(tx, project_id, &checkout)
    })
}

pub(crate) fn relocate(
    conn: &Connection,
    project_id: &str,
    workspace_id: &str,
    root: &Path,
) -> Result<ProjectRecord> {
    validate_id(workspace_id, "workspace:")?;
    let checkout = checkout::Checkout::for_enrollment(conn, root)?;
    write(conn, project_id, |tx| {
        require_project(tx, project_id)?;
        let retired = tx.execute(
            "UPDATE project_roots SET active = 0 WHERE project_id = ?1 AND workspace_id = ?2 AND active = 1",
            params![project_id, workspace_id],
        )?;
        if retired == 0 {
            return Err(ProjectError::NotFound);
        }
        enroll(tx, project_id, &checkout)
    })
}

// Filesystem I/O completes before taking SQLite's writer lock. If the named
// directory changes in the interim, resolution of this exact fingerprint fails.
fn enroll(conn: &Connection, project_id: &str, checkout: &checkout::Checkout) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM project_roots WHERE active = 1 AND (path = ?1 OR directory_identity = ?2))",
        params![checkout.path, checkout.identity], |row| row.get(0),
    )?;
    if exists {
        return Err(ProjectError::Conflict("checkout path or directory already has an active enrollment; use its Project and workspace ID to relocate it"));
    }
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM project_roots WHERE project_id = ?1 AND active = 1",
        [project_id],
        |row| row.get(0),
    )?;
    if count >= MAX_ROOTS as i64 {
        return Err(ProjectError::Conflict(
            "Project has reached the active root limit",
        ));
    }
    conn.execute(
        "INSERT INTO project_roots(workspace_id, project_id, path, directory_identity, active) VALUES (?1, ?2, ?3, ?4, 1)",
        params![format!("workspace:{}", Uuid::new_v4()), project_id, checkout.path, checkout.identity],
    )?;
    Ok(())
}

pub(crate) fn resolve_root(conn: &Connection, root: &Path) -> Result<Option<ResolvedRoot>> {
    let Some(checkout) = checkout::Checkout::open(conn, root)? else {
        return Ok(None);
    };
    Ok(conn.query_row(
        "SELECT project_id, workspace_id FROM project_roots WHERE active = 1 AND path = ?1 AND directory_identity = ?2",
        params![checkout.path, checkout.identity],
        |row| Ok(ResolvedRoot {
            project_id: row.get(0)?,
            workspace_id: row.get(1)?,
            #[cfg(unix)]
            directory_identity: checkout.identity.clone(),
        }),
    ).optional()?)
}

pub(crate) fn associate(
    conn: &Connection,
    project_id: &str,
    source: &str,
    reference: &str,
) -> Result<ProjectRecord> {
    validate_ref(source, reference)?;
    if source != "cave" {
        return Err(ProjectError::Invalid(
            "only Cave references can be associated; Coven references are minted by the daemon",
        ));
    }
    write(conn, project_id, |tx| {
        require_project(tx, project_id)?;
        if let Some(owner) = alias_owner(tx, source, reference)? {
            return if owner == project_id {
                Ok(())
            } else {
                Err(ProjectError::Conflict(
                    "Cave reference is associated with another Project",
                ))
            };
        }
        let count: i64 = tx.query_row(
            "SELECT count(*) FROM project_refs WHERE project_id = ?1",
            [project_id],
            |row| row.get(0),
        )?;
        if count >= MAX_ALIASES as i64 {
            return Err(ProjectError::Conflict(
                "Project has reached the associated reference limit",
            ));
        }
        tx.execute(
            "INSERT INTO project_refs(source, reference, project_id) VALUES (?1, ?2, ?3)",
            params![source, reference, project_id],
        )?;
        Ok(())
    })
}

fn alias_owner(conn: &Connection, source: &str, reference: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT project_id FROM project_refs WHERE source = ?1 AND reference = ?2",
            params![source, reference],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn resolve_ref(
    conn: &Connection,
    source: &str,
    reference: &str,
) -> Result<Option<ProjectRecord>> {
    validate_ref(source, reference)?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let record = if source == "coven" {
        match read_record(&tx, reference) {
            Ok(record) => Some(record),
            Err(ProjectError::NotFound) => None,
            Err(error) => return Err(error),
        }
    } else {
        alias_owner(&tx, source, reference)?
            .map(|id| match read_record(&tx, &id) {
                Err(ProjectError::NotFound) => Err(ProjectError::Store(anyhow::anyhow!(
                    "associated Project is missing from the registry"
                ))),
                result => result,
            })
            .transpose()?
    };
    tx.commit()?;
    Ok(record)
}

pub(crate) fn get(conn: &Connection, id: &str) -> Result<ProjectRecord> {
    validate_id(id, "project:")?;
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let record = read_record(&tx, id)?;
    tx.commit()?;
    Ok(record)
}

fn read_record(conn: &Connection, id: &str) -> Result<ProjectRecord> {
    let (schema_version, display_name) = conn
        .query_row(
            "SELECT schema_version, display_name FROM projects WHERE project_id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(ProjectError::NotFound)?;
    let mut stmt = conn.prepare_cached("SELECT workspace_id, path FROM project_roots WHERE project_id = ?1 AND active = 1 ORDER BY workspace_id LIMIT ?2")?;
    let roots = stmt
        .query_map(params![id, MAX_ROOTS as i64 + 1], |row| {
            Ok(ProjectRoot {
                workspace_id: row.get(0)?,
                path: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if roots.len() > MAX_ROOTS {
        return Err(ProjectError::Store(anyhow::anyhow!(
            "stored Project exceeds its active root limit"
        )));
    }
    let mut stmt = conn.prepare_cached("SELECT source, reference FROM project_refs WHERE project_id = ?1 ORDER BY source, reference LIMIT ?2")?;
    let mut refs = vec![ProjectRef {
        source: "coven".into(),
        reference: id.into(),
    }];
    for item in stmt.query_map(params![id, MAX_ALIASES as i64 + 1], |row| {
        Ok(ProjectRef {
            source: row.get(0)?,
            reference: row.get(1)?,
        })
    })? {
        refs.push(item?);
    }
    if refs.len() > MAX_ALIASES + 1 {
        return Err(ProjectError::Store(anyhow::anyhow!(
            "stored Project exceeds its associated reference limit"
        )));
    }
    Ok(ProjectRecord {
        schema_version,
        project_id: id.into(),
        display_name,
        roots,
        refs,
    })
}

pub(crate) fn list(conn: &Connection, limit: usize, cursor: Option<&str>) -> Result<ProjectPage> {
    if !(1..=100).contains(&limit) {
        return Err(ProjectError::Invalid(
            "Project page limit must be between 1 and 100",
        ));
    }
    if let Some(id) = cursor {
        validate_id(id, "project:")?;
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let mut stmt = tx.prepare_cached(
        "SELECT project_id FROM projects WHERE project_id > ?1 ORDER BY project_id LIMIT ?2",
    )?;
    let mut ids = stmt.query(params![cursor.unwrap_or(""), limit as i64 + 1])?;
    let mut projects = Vec::new();
    // Includes the response envelope, delimiters and the longest continuation cursor.
    let mut body_bytes = 256_usize;
    let mut has_more = false;
    while let Some(row) = ids.next()? {
        if projects.len() == limit {
            has_more = true;
            break;
        }
        let id: String = row.get(0)?;
        let record = read_record(&tx, &id)?;
        body_bytes += serde_json::to_vec(&record)
            .map_err(|error| ProjectError::Store(error.into()))?
            .len()
            + 1;
        if body_bytes > coven_client::MAX_RESPONSE_BODY_BYTES {
            if projects.is_empty() {
                return Err(ProjectError::Store(anyhow::anyhow!(
                    "stored Project exceeds the maximum response size"
                )));
            }
            has_more = true;
            break;
        }
        projects.push(record);
    }
    drop(ids);
    drop(stmt);
    tx.commit()?;
    let next_cursor = has_more.then(|| {
        projects
            .last()
            .expect("a page with a continuation contains a Project")
            .project_id
            .clone()
    });
    Ok(ProjectPage {
        projects,
        next_cursor,
    })
}
