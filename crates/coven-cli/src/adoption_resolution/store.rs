//! Durable authority and append-only O4 evidence. No runtime or policy decisions.

use rusqlite::{functions::FunctionFlags, params, Connection, OptionalExtension};
use uuid::Uuid;

use super::{
    canonical_uuid, AdoptionEvidence, Disposition, FenceEvidence, FenceScope, QueryItem, QueryPage,
    QueryRequest, ResolutionData, ResolutionError, ResolutionRequest, CONTRACT,
};
use crate::store::RequestAdoptionOperation;

#[derive(Clone, PartialEq, Eq)]
pub struct AuthorityState {
    pub id: String,
    pub cursor_key: [u8; 32],
    pub continuity_ready: bool,
}

pub fn register_writer(conn: &Connection) -> anyhow::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("coven_o4_writer_format", 0, flags, |_| Ok(1_i64))?;
    conn.create_scalar_function("coven_o4_binding_valid", 1, flags, |ctx| {
        let encoded: String = ctx.get(0)?;
        let valid = super::parse_unique_value(&encoded)
            .ok()
            .and_then(|value| crate::execution_binding::parse(&value).ok())
            .is_some_and(|binding| {
                serde_json::to_string(&binding).ok().as_deref() == Some(&encoded)
            });
        Ok(i64::from(valid))
    })?;
    conn.create_scalar_function("coven_o4_request_valid", 3, flags, |ctx| {
        let request = crate::request_adoption::RequestAdoption {
            contract: ctx.get(0)?,
            key: ctx.get(1)?,
            request_digest: ctx.get(2)?,
        };
        Ok(i64::from(request.validate().is_ok()))
    })?;
    conn.create_scalar_function("coven_o4_uuid_valid", 1, flags, |ctx| {
        let id: String = ctx.get(0)?;
        Ok(i64::from(canonical_uuid(&id)))
    })?;
    Ok(())
}

pub fn read_authority(conn: &Connection) -> Result<AuthorityState, ResolutionError> {
    let (format, id, key, continuity): (i64, String, Vec<u8>, i64) = conn.query_row(
        "SELECT format_version, authority_id, cursor_key, continuity_ready FROM adoption_resolution_authority WHERE singleton=1",
        [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).map_err(|_| ResolutionError::AuthorityLost)?;
    if format != 1 || !canonical_uuid(&id) || !matches!(continuity, 0 | 1) {
        return Err(ResolutionError::AuthorityLost);
    }
    let cursor_key = key.try_into().map_err(|_| ResolutionError::AuthorityLost)?;
    Ok(AuthorityState {
        id,
        cursor_key,
        continuity_ready: continuity == 1,
    })
}

pub fn check_authority(conn: &Connection, expected: &str) -> Result<(), ResolutionError> {
    let state = read_authority(conn)?;
    if state.id != expected || !state.continuity_ready {
        return Err(ResolutionError::AuthorityLost);
    }
    // Operators must quarantine a restored/forked lineage before starting it.
    // Copied authority ids cannot detect arbitrary same-path backup rollback.
    // Existence alone refuses; the marker's contents are never read or logged.
    if let Some(home) = conn
        .path()
        .and_then(|path| std::path::Path::new(path).parent())
    {
        match std::fs::symlink_metadata(home.join("adoption-resolution.quarantine")) {
            Ok(_) => return Err(ResolutionError::AuthorityLost),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(ResolutionError::Store),
        }
    }
    Ok(())
}

pub fn initialize(conn: &Connection) -> Result<AuthorityState, ResolutionError> {
    let count: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('adoption_resolution_authority','adoption_exclusions','adoption_resolution_entries')", [], |row| row.get(0)).map_err(|_| ResolutionError::Store)?;
    if count != 0 && count != 3 {
        return Err(ResolutionError::Store);
    }
    if count == 3 {
        validate_schema(conn)?;
        let state = read_authority(conn)?;
        validate_retained(conn)?;
        // The migration already committed in FULL mode. A retry still owes
        // both checked directory syncs if the post-COMMIT barrier failed.
        // Use an empty durable transaction for those syncs: writing a random
        // barrier marker on every ordinary open changes even a store whose
        // first command must refuse because of unrelated page corruption.
        crate::store::durable_transaction(conn, || Ok(())).map_err(|_| ResolutionError::Store)?;
        return Ok(state);
    }
    crate::store::durable_transaction(conn, || {
        // Recheck after the writer lock: a competing initializer may have won.
        let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='adoption_resolution_authority')", [], |row| row.get(0))?;
        if exists { return Ok(()); }
        conn.execute_batch(SCHEMA)?;
        // A migration cannot establish that a pre-O4 runtime which already
        // crossed adoption commit has stopped. Retain a permanent quarantine;
        // ordinary reopen must never turn that uncertainty into readiness.
        conn.execute("INSERT INTO adoption_resolution_authority(singleton,format_version,authority_id,cursor_key,continuity_ready) VALUES(1,1,?1,?2,NOT EXISTS(SELECT 1 FROM request_adoptions))", params![Uuid::new_v4().to_string(), rand::random::<[u8; 32]>().as_slice()])?;
        conn.execute_batch(GUARDS)?;
        // Stable backfill sequence, independent of query plans and reopen order.
        conn.execute_batch("INSERT INTO adoption_resolution_entries(source_kind,source_id,principal_ref,project_digest,graph_id,parent_session_id)
            SELECT 'adoption',id,principal_ref,project_digest,graph_id,json_extract(execution_binding_json,'$.parent.sessionId')
            FROM request_adoptions WHERE operation='launch' ORDER BY id;")?;
        validate_retained(conn)?;
        Ok(())
    }).map_err(|_| ResolutionError::Store)?;
    read_authority(conn)
}

// Readiness verifies the exact installed SQL, not just table names. Missing
// or changed write guards must never leave a fence capability advertised.
fn validate_schema(conn: &Connection) -> Result<(), ResolutionError> {
    fn normalized(sql: &str) -> String {
        sql.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .trim_end_matches(';')
            .to_owned()
    }
    let mut expected = Vec::new();
    for statement in SCHEMA
        .split(";\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let name = if statement.starts_with("CREATE UNIQUE INDEX") {
            statement.split_whitespace().nth(3)
        } else {
            statement.split_whitespace().nth(2)
        }
        .ok_or(ResolutionError::Store)?;
        expected.push((name, normalized(statement)));
    }
    for definition in GUARDS.split("CREATE TRIGGER IF NOT EXISTS ").skip(1) {
        let name = definition
            .split_whitespace()
            .next()
            .ok_or(ResolutionError::Store)?;
        expected.push((
            name,
            normalized(&format!("CREATE TRIGGER {}", definition.trim())),
        ));
    }
    for (name, expected_sql) in expected {
        let installed: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name=?1",
                [name],
                |row| row.get(0),
            )
            .map_err(|_| ResolutionError::Store)?;
        if normalized(&installed) != expected_sql {
            return Err(ResolutionError::Store);
        }
    }
    Ok(())
}

fn validate_retained(conn: &Connection) -> Result<(), ResolutionError> {
    let mut statement = conn
        .prepare("SELECT id FROM request_adoptions ORDER BY id")
        .map_err(|_| ResolutionError::Store)?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| ResolutionError::Store)?;
    for id in ids {
        crate::store::load_request_adoption_by_id(conn, &id.map_err(|_| ResolutionError::Store)?)
            .map_err(|_| ResolutionError::Store)?
            .ok_or(ResolutionError::Store)?;
    }
    // Missing or dangling index entries cannot silently omit discoveries.
    let inconsistent: bool = conn.query_row("SELECT EXISTS(
        SELECT 1 FROM request_adoptions a WHERE a.operation='launch' AND NOT EXISTS(
            SELECT 1 FROM adoption_resolution_entries e WHERE e.source_kind='adoption' AND e.source_id=a.id
                AND e.principal_ref=a.principal_ref AND e.project_digest=a.project_digest AND e.graph_id=a.graph_id
                AND e.parent_session_id IS json_extract(a.execution_binding_json,'$.parent.sessionId'))
        UNION ALL SELECT 1 FROM adoption_exclusions f WHERE f.operation='launch' AND NOT EXISTS(
            SELECT 1 FROM adoption_resolution_entries e WHERE e.source_kind='exclusion' AND e.source_id=f.id
                AND e.principal_ref=f.principal_ref AND e.project_digest=f.project_digest AND e.graph_id=f.graph_id
                AND e.parent_session_id IS json_extract(f.execution_binding_json,'$.parent.sessionId'))
        UNION ALL SELECT 1 FROM adoption_resolution_entries e WHERE
            (e.source_kind='adoption' AND NOT EXISTS(SELECT 1 FROM request_adoptions a WHERE a.id=e.source_id AND a.operation='launch')) OR
            (e.source_kind='exclusion' AND NOT EXISTS(SELECT 1 FROM adoption_exclusions f WHERE f.id=e.source_id AND f.operation='launch'))
        UNION ALL SELECT 1 FROM adoption_exclusions f JOIN request_adoptions a ON a.adoption_key=f.adoption_key OR
            (a.operation='launch' AND f.operation='launch' AND a.principal_ref=f.principal_ref AND a.project_digest=f.project_digest
                AND a.graph_id=f.graph_id AND a.node_id=f.node_id AND a.attempt_id=f.attempt_id)
    )", [], |row| row.get(0)).map_err(|_| ResolutionError::Store)?;
    if inconsistent {
        return Err(ResolutionError::Store);
    }
    let mut statement = conn
        .prepare("SELECT id FROM adoption_exclusions ORDER BY id")
        .map_err(|_| ResolutionError::Store)?;
    let ids = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|_| ResolutionError::Store)?;
    for id in ids {
        read_fence_id(conn, &id.map_err(|_| ResolutionError::Store)?)?;
    }
    Ok(())
}

struct RetainedFence {
    request: ResolutionRequest,
    evidence: FenceEvidence,
}

struct RawFence {
    key: String,
    contract: String,
    operation: String,
    digest: String,
    target: Option<String>,
    binding: String,
    committed: String,
    principal: Option<String>,
    project: Option<String>,
    graph: Option<String>,
    node: Option<String>,
    attempt: Option<String>,
}

fn read_fence_id(conn: &Connection, id: &str) -> Result<RetainedFence, ResolutionError> {
    let RawFence { key, contract, operation, digest, target, binding, committed, principal, project, graph, node, attempt } = conn.query_row(
        "SELECT adoption_key,contract,operation,request_digest,session_id,execution_binding_json,committed_at,principal_ref,project_digest,graph_id,node_id,attempt_id FROM adoption_exclusions WHERE id=?1", [id],
        |row| Ok(RawFence {
            key: row.get(0)?, contract: row.get(1)?, operation: row.get(2)?, digest: row.get(3)?, target: row.get(4)?, binding: row.get(5)?, committed: row.get(6)?, principal: row.get(7)?, project: row.get(8)?, graph: row.get(9)?, node: row.get(10)?, attempt: row.get(11)?,
        }),
    ).map_err(|_| ResolutionError::Store)?;
    let state = read_authority(conn)?;
    let binding_value = super::parse_unique_value(&binding).map_err(|_| ResolutionError::Store)?;
    let raw = serde_json::json!({"contract": CONTRACT,"expectedAuthorityId":state.id,"operation":operation,"sessionId":target,
        "executionBinding":binding_value,"requestAdoption":{"contract":contract,"key":key,"requestDigest":digest}});
    let request =
        super::parse_resolution_body(&raw.to_string()).map_err(|_| ResolutionError::Store)?;
    if !canonical_uuid(id)
        || !canonical_time(&committed)
        || serde_json::to_string(&request.execution_binding)
            .ok()
            .as_deref()
            != Some(&binding)
    {
        return Err(ResolutionError::Store);
    }
    let b = &request.execution_binding;
    let scope = match request.operation {
        RequestAdoptionOperation::Launch => {
            if principal.as_deref() != Some(&b.principal_ref)
                || project.as_deref() != Some(&b.project_digest)
                || graph.as_deref() != Some(&b.graph_id)
                || node.as_deref() != Some(&b.node_id)
                || attempt.as_deref() != Some(&b.attempt_id)
            {
                return Err(ResolutionError::Store);
            }
            FenceScope::RequestAndAttempt
        }
        RequestAdoptionOperation::Input => {
            if [principal, project, graph, node, attempt]
                .iter()
                .any(Option::is_some)
            {
                return Err(ResolutionError::Store);
            }
            let stored: Option<String> = conn
                .query_row(
                    "SELECT execution_binding_json FROM sessions WHERE id=?1",
                    [&request.session_id],
                    |row| row.get(0),
                )
                .map_err(|_| ResolutionError::Store)?;
            if stored.as_deref() != Some(&binding) {
                return Err(ResolutionError::Store);
            }
            FenceScope::Request
        }
    };
    Ok(RetainedFence {
        request,
        evidence: FenceEvidence {
            id: id.to_owned(),
            committed_at: committed,
            scope,
        },
    })
}

fn canonical_time(value: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(value).is_ok_and(|time| {
        value.ends_with('Z')
            && [
                chrono::SecondsFormat::Secs,
                chrono::SecondsFormat::Millis,
                chrono::SecondsFormat::Micros,
                chrono::SecondsFormat::Nanos,
            ]
            .iter()
            .any(|precision| time.to_rfc3339_opts(*precision, true) == value)
    })
}

pub fn read_exact(
    conn: &Connection,
    request: &ResolutionRequest,
) -> Result<ResolutionData, ResolutionError> {
    if conn.is_autocommit() {
        let tx = conn
            .unchecked_transaction()
            .map_err(|_| ResolutionError::Store)?;
        let result = read_exact_snapshot(&tx, request)?;
        tx.commit().map_err(|_| ResolutionError::Store)?;
        Ok(result)
    } else {
        read_exact_snapshot(conn, request)
    }
}

fn read_exact_snapshot(
    conn: &Connection,
    request: &ResolutionRequest,
) -> Result<ResolutionData, ResolutionError> {
    check_authority(conn, &request.expected_authority_id)?;
    retained_exact(conn, request)
}

// Decode rows inside the caller's checked snapshot. Retention alone does
// not authorize disclosure or establish authority continuity.
fn retained_exact(
    conn: &Connection,
    request: &ResolutionRequest,
) -> Result<ResolutionData, ResolutionError> {
    let b = &request.execution_binding;
    let by_key = crate::store::load_request_adoption_by_key(conn, &request.request_adoption.key)
        .map_err(|_| ResolutionError::Store)?;
    if let Some(record) = by_key {
        if crate::store::keyed_adoption_mismatch(
            &record,
            request.operation,
            request.session_id.as_deref(),
            &request.request_adoption,
            b,
        )
        .map_err(|_| ResolutionError::Store)?
        .is_some()
        {
            return Err(ResolutionError::Conflict("requestAdoption.key"));
        }
        let session = crate::store::get_session(conn, &record.session_id)
            .map_err(|_| ResolutionError::Store)?
            .ok_or(ResolutionError::Store)?;
        validate_session_status(&session.status)?;
        let operation = if request.operation == RequestAdoptionOperation::Launch {
            "launch"
        } else {
            "input"
        };
        return Ok(ResolutionData {
            contract: CONTRACT,
            authority_id: request.expected_authority_id.clone(),
            disposition: Disposition::Adopted,
            adoption: Some(AdoptionEvidence {
                operation,
                session_id: record.session_id,
                adopted_at: record.adopted_at,
                session_status: session.status,
                delivery: "not_asserted",
            }),
            fence: None,
        });
    }
    let by_key: Option<String> = conn
        .query_row(
            "SELECT id FROM adoption_exclusions WHERE adoption_key=?1",
            [&request.request_adoption.key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| ResolutionError::Store)?;
    if let Some(id) = by_key {
        let fence = read_fence_id(conn, &id)?;
        if fence.request != *request {
            return Err(ResolutionError::Conflict("requestAdoption.key"));
        }
        return Ok(ResolutionData {
            contract: CONTRACT,
            authority_id: request.expected_authority_id.clone(),
            disposition: Disposition::ProvenNotAdopted,
            adoption: None,
            fence: Some(fence.evidence),
        });
    }
    if request.operation == RequestAdoptionOperation::Launch {
        if let Some(record) = crate::store::load_launch_adoption_by_scope(conn, b)
            .map_err(|_| ResolutionError::Store)?
        {
            return Err(if record.adoption_key.is_none() {
                ResolutionError::Unknown
            } else {
                ResolutionError::Conflict("executionBinding.attemptId")
            });
        }
    }
    if request.operation == RequestAdoptionOperation::Launch {
        let by_scope: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM adoption_exclusions WHERE operation='launch' AND principal_ref=?1 AND project_digest=?2 AND graph_id=?3 AND node_id=?4 AND attempt_id=?5)", params![b.principal_ref,b.project_digest,b.graph_id,b.node_id,b.attempt_id], |row|row.get(0)).map_err(|_|ResolutionError::Store)?;
        if by_scope {
            return Err(ResolutionError::Conflict("executionBinding.attemptId"));
        }
    }
    Ok(ResolutionData {
        contract: CONTRACT,
        authority_id: request.expected_authority_id.clone(),
        disposition: Disposition::Unknown,
        adoption: None,
        fence: None,
    })
}

pub fn commit_absent_fence(
    conn: &Connection,
    request: &ResolutionRequest,
    now: &str,
) -> Result<ResolutionData, ResolutionError> {
    // The caller owns the immediate durable transaction and its final barrier.
    let synchronous: i64 = conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .map_err(|_| ResolutionError::Store)?;
    let fullfsync: bool = conn
        .pragma_query_value(None, "fullfsync", |row| row.get(0))
        .map_err(|_| ResolutionError::Store)?;
    if conn.is_autocommit() || synchronous < 2 || !fullfsync || !canonical_time(now) {
        return Err(ResolutionError::Store);
    }
    let existing = read_exact_snapshot(conn, request)?;
    if existing.disposition != Disposition::Unknown {
        return Ok(existing);
    }
    let b = &request.execution_binding;
    if request.operation == RequestAdoptionOperation::Input {
        let stored: Option<Option<String>> = conn
            .query_row(
                "SELECT execution_binding_json FROM sessions WHERE id=?1",
                [&request.session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| ResolutionError::Store)?;
        let raw = stored.flatten().ok_or(ResolutionError::Unknown)?;
        let value = super::parse_unique_value(&raw).map_err(|_| ResolutionError::Store)?;
        let binding =
            crate::execution_binding::parse(&value).map_err(|_| ResolutionError::Store)?;
        if serde_json::to_string(&binding).map_err(|_| ResolutionError::Store)? != raw {
            return Err(ResolutionError::Store);
        }
        if let Some(path) = binding.first_mismatch_path(b) {
            return Err(ResolutionError::BindingMismatch(path));
        }
    }
    check_authority(conn, &request.expected_authority_id)?;
    let launch = request.operation == RequestAdoptionOperation::Launch;
    let id = Uuid::new_v4().to_string();
    conn.execute("INSERT INTO adoption_exclusions(id,adoption_key,contract,operation,request_digest,session_id,execution_binding_json,principal_ref,project_digest,graph_id,node_id,attempt_id,committed_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![id,request.request_adoption.key,request.request_adoption.contract,if launch {"launch"} else {"input"},request.request_adoption.request_digest,request.session_id,serde_json::to_string(b).map_err(|_|ResolutionError::Store)?,
            launch.then_some(&b.principal_ref),launch.then_some(&b.project_digest),launch.then_some(&b.graph_id),launch.then_some(&b.node_id),launch.then_some(&b.attempt_id),now]).map_err(|_|ResolutionError::Store)?;
    read_exact_snapshot(conn, request)
}

const SCHEMA: &str = r#"
CREATE TABLE adoption_resolution_authority (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), format_version INTEGER NOT NULL CHECK(format_version=1),
 authority_id TEXT NOT NULL, cursor_key BLOB NOT NULL CHECK(length(cursor_key)=32),
 continuity_ready INTEGER NOT NULL CHECK(continuity_ready IN (0,1))
) WITHOUT ROWID;
CREATE TABLE adoption_exclusions (
 id TEXT PRIMARY KEY NOT NULL, adoption_key TEXT NOT NULL UNIQUE, contract TEXT NOT NULL,
 operation TEXT NOT NULL CHECK(operation IN ('launch','input')), request_digest TEXT NOT NULL,
 session_id TEXT REFERENCES sessions(id) ON DELETE RESTRICT, execution_binding_json TEXT NOT NULL,
 principal_ref TEXT, project_digest TEXT, graph_id TEXT, node_id TEXT, attempt_id TEXT, committed_at TEXT NOT NULL,
 CHECK((operation='launch' AND session_id IS NULL AND principal_ref IS NOT NULL AND project_digest IS NOT NULL AND graph_id IS NOT NULL AND node_id IS NOT NULL AND attempt_id IS NOT NULL)
 OR (operation='input' AND session_id IS NOT NULL AND principal_ref IS NULL AND project_digest IS NULL AND graph_id IS NULL AND node_id IS NULL AND attempt_id IS NULL))
) WITHOUT ROWID;
CREATE UNIQUE INDEX adoption_exclusions_launch_attempt ON adoption_exclusions(principal_ref,project_digest,graph_id,node_id,attempt_id) WHERE operation='launch';
CREATE TABLE adoption_resolution_entries (
 sequence INTEGER PRIMARY KEY AUTOINCREMENT, source_kind TEXT NOT NULL CHECK(source_kind IN ('adoption','exclusion')),
 source_id TEXT NOT NULL, principal_ref TEXT NOT NULL, project_digest TEXT NOT NULL, graph_id TEXT NOT NULL, parent_session_id TEXT,
 UNIQUE(source_kind,source_id)
);
CREATE INDEX adoption_resolution_selector ON adoption_resolution_entries(principal_ref,project_digest,graph_id,sequence);
"#;

const GUARDS: &str = r#"
CREATE TRIGGER IF NOT EXISTS o4_authority_no_update BEFORE UPDATE ON adoption_resolution_authority BEGIN SELECT RAISE(ABORT,'O4 authority is immutable'); END;
CREATE TRIGGER IF NOT EXISTS o4_authority_no_delete BEFORE DELETE ON adoption_resolution_authority BEGIN SELECT RAISE(ABORT,'O4 authority is retained'); END;
CREATE TRIGGER IF NOT EXISTS o4_authority_no_replace BEFORE INSERT ON adoption_resolution_authority WHEN EXISTS(SELECT 1 FROM adoption_resolution_authority) BEGIN SELECT RAISE(ABORT,'O4 authority is retained'); END;
CREATE TRIGGER IF NOT EXISTS o4_exclusions_no_update BEFORE UPDATE ON adoption_exclusions BEGIN SELECT RAISE(ABORT,'O4 exclusions are immutable'); END;
CREATE TRIGGER IF NOT EXISTS o4_exclusions_no_delete BEFORE DELETE ON adoption_exclusions BEGIN SELECT RAISE(ABORT,'O4 exclusions are retained'); END;
CREATE TRIGGER IF NOT EXISTS o4_entries_no_update BEFORE UPDATE ON adoption_resolution_entries BEGIN SELECT RAISE(ABORT,'O4 discovery is immutable'); END;
CREATE TRIGGER IF NOT EXISTS o4_entries_no_delete BEFORE DELETE ON adoption_resolution_entries BEGIN SELECT RAISE(ABORT,'O4 discovery is retained'); END;
CREATE TRIGGER IF NOT EXISTS o4_adoption_guard BEFORE INSERT ON request_adoptions BEGIN
 SELECT CASE WHEN coven_o4_writer_format()!=1 THEN RAISE(ABORT,'O4 writer format required') END;
 -- Preserve O3 retained-identity precedence before new syntax checks.
 SELECT CASE WHEN EXISTS(SELECT 1 FROM request_adoptions a WHERE a.id=NEW.id OR (NEW.rowid != -1 AND a.rowid=NEW.rowid) OR (NEW.adoption_key IS NOT NULL AND a.adoption_key=NEW.adoption_key) OR (NEW.operation='launch' AND a.operation='launch' AND (a.session_id=NEW.session_id OR (a.principal_ref=NEW.principal_ref AND a.project_digest=NEW.project_digest AND a.graph_id=NEW.graph_id AND a.node_id=NEW.node_id AND a.attempt_id=NEW.attempt_id)))) THEN RAISE(ABORT,'request adoptions are retained') END;
 SELECT CASE WHEN coven_o4_binding_valid(NEW.execution_binding_json)!=1 OR NOT EXISTS(SELECT 1 FROM sessions WHERE id=NEW.session_id AND execution_binding_json=NEW.execution_binding_json) THEN RAISE(ABORT,'invalid O4 adoption binding') END;
 SELECT CASE WHEN NEW.adoption_key IS NOT NULL AND coven_o4_request_valid(NEW.contract,NEW.adoption_key,NEW.request_digest)!=1 THEN RAISE(ABORT,'invalid O4 adoption identity') END;
 SELECT CASE WHEN NEW.operation='launch' AND (NEW.request_digest IS NOT json_extract(NEW.execution_binding_json,'$.requestDigest') OR NEW.principal_ref IS NOT json_extract(NEW.execution_binding_json,'$.principalRef') OR NEW.project_digest IS NOT json_extract(NEW.execution_binding_json,'$.projectDigest') OR NEW.graph_id IS NOT json_extract(NEW.execution_binding_json,'$.graphId') OR NEW.node_id IS NOT json_extract(NEW.execution_binding_json,'$.nodeId') OR NEW.attempt_id IS NOT json_extract(NEW.execution_binding_json,'$.attemptId')) THEN RAISE(ABORT,'invalid O4 launch scope') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM adoption_exclusions f WHERE f.adoption_key=NEW.adoption_key OR (NEW.operation='launch' AND f.operation='launch' AND f.principal_ref=NEW.principal_ref AND f.project_digest=NEW.project_digest AND f.graph_id=NEW.graph_id AND f.node_id=NEW.node_id AND f.attempt_id=NEW.attempt_id)) THEN RAISE(ABORT,'O4 request is excluded') END;
END;
CREATE TRIGGER IF NOT EXISTS o4_exclusion_guard BEFORE INSERT ON adoption_exclusions BEGIN
 SELECT CASE WHEN coven_o4_writer_format()!=1 THEN RAISE(ABORT,'O4 writer format required') END;
 SELECT CASE WHEN coven_o4_uuid_valid(NEW.id)!=1 OR coven_o4_binding_valid(NEW.execution_binding_json)!=1 OR coven_o4_request_valid(NEW.contract,NEW.adoption_key,NEW.request_digest)!=1 THEN RAISE(ABORT,'invalid O4 exclusion identity') END;
 SELECT CASE WHEN NEW.operation='launch' AND (NEW.request_digest IS NOT json_extract(NEW.execution_binding_json,'$.requestDigest') OR NEW.principal_ref IS NOT json_extract(NEW.execution_binding_json,'$.principalRef') OR NEW.project_digest IS NOT json_extract(NEW.execution_binding_json,'$.projectDigest') OR NEW.graph_id IS NOT json_extract(NEW.execution_binding_json,'$.graphId') OR NEW.node_id IS NOT json_extract(NEW.execution_binding_json,'$.nodeId') OR NEW.attempt_id IS NOT json_extract(NEW.execution_binding_json,'$.attemptId')) THEN RAISE(ABORT,'invalid O4 exclusion scope') END;
 SELECT CASE WHEN NEW.operation='input' AND (coven_o4_uuid_valid(NEW.session_id)!=1 OR NOT EXISTS(SELECT 1 FROM sessions WHERE id=NEW.session_id AND execution_binding_json=NEW.execution_binding_json)) THEN RAISE(ABORT,'invalid O4 input target') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM request_adoptions a WHERE a.adoption_key=NEW.adoption_key OR (NEW.operation='launch' AND a.operation='launch' AND a.principal_ref=NEW.principal_ref AND a.project_digest=NEW.project_digest AND a.graph_id=NEW.graph_id AND a.node_id=NEW.node_id AND a.attempt_id=NEW.attempt_id)) THEN RAISE(ABORT,'O4 request is adopted') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM adoption_exclusions f WHERE f.id=NEW.id OR f.adoption_key=NEW.adoption_key OR (NEW.operation='launch' AND f.operation='launch' AND f.principal_ref=NEW.principal_ref AND f.project_digest=NEW.project_digest AND f.graph_id=NEW.graph_id AND f.node_id=NEW.node_id AND f.attempt_id=NEW.attempt_id)) THEN RAISE(ABORT,'O4 exclusions are retained') END;
END;
CREATE TRIGGER IF NOT EXISTS o4_entry_guard BEFORE INSERT ON adoption_resolution_entries BEGIN
 SELECT CASE WHEN coven_o4_writer_format()!=1 THEN RAISE(ABORT,'O4 writer format required') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM adoption_resolution_entries WHERE sequence=NEW.sequence OR (source_kind=NEW.source_kind AND source_id=NEW.source_id)) THEN RAISE(ABORT,'O4 discovery is retained') END;
 SELECT CASE WHEN NOT EXISTS(
 SELECT 1 FROM request_adoptions a WHERE NEW.source_kind='adoption' AND a.id=NEW.source_id AND a.operation='launch' AND a.principal_ref=NEW.principal_ref AND a.project_digest=NEW.project_digest AND a.graph_id=NEW.graph_id AND NEW.parent_session_id IS json_extract(a.execution_binding_json,'$.parent.sessionId')
 UNION ALL SELECT 1 FROM adoption_exclusions f WHERE NEW.source_kind='exclusion' AND f.id=NEW.source_id AND f.operation='launch' AND f.principal_ref=NEW.principal_ref AND f.project_digest=NEW.project_digest AND f.graph_id=NEW.graph_id AND NEW.parent_session_id IS json_extract(f.execution_binding_json,'$.parent.sessionId')) THEN RAISE(ABORT,'invalid O4 discovery source') END;
END;
CREATE TRIGGER IF NOT EXISTS o4_adoption_index AFTER INSERT ON request_adoptions WHEN NEW.operation='launch' BEGIN
 INSERT INTO adoption_resolution_entries(source_kind,source_id,principal_ref,project_digest,graph_id,parent_session_id) VALUES('adoption',NEW.id,NEW.principal_ref,NEW.project_digest,NEW.graph_id,json_extract(NEW.execution_binding_json,'$.parent.sessionId'));
END;
CREATE TRIGGER IF NOT EXISTS o4_exclusion_index AFTER INSERT ON adoption_exclusions WHEN NEW.operation='launch' BEGIN
 INSERT INTO adoption_resolution_entries(source_kind,source_id,principal_ref,project_digest,graph_id,parent_session_id) VALUES('exclusion',NEW.id,NEW.principal_ref,NEW.project_digest,NEW.graph_id,json_extract(NEW.execution_binding_json,'$.parent.sessionId'));
END;
"#;

fn classify_error(error: anyhow::Error) -> ResolutionError {
    if let Some(resolution) = error.downcast_ref::<ResolutionError>() {
        return *resolution;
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

// General CLI store opens may harden permissions. Recovery reads instead
// validate an already private regular file and never repair its metadata.
fn open_recovery_read_only(home: &std::path::Path) -> Result<Connection, ResolutionError> {
    let path = home.join("coven.sqlite3");
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ResolutionError::AuthorityLost
        } else {
            ResolutionError::Store
        }
    })?;
    if !metadata.file_type().is_file() {
        return Err(ResolutionError::Store);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(ResolutionError::Store);
        }
    }
    // SQLite NOFOLLOW also rejects aliases in parent components (for
    // example macOS /var -> /private/var). Resolve the existing directory,
    // while retaining the final filename so a symlinked database is refused.
    let parent = path.parent().ok_or(ResolutionError::Store)?;
    let physical_path = std::fs::canonicalize(parent)
        .map_err(|_| ResolutionError::Store)?
        .join(path.file_name().ok_or(ResolutionError::Store)?);
    // A ready daemon retains an initialized store connection. Without its
    // WAL reader state, SQLite can create -wal/-shm even for a read-only
    // connection. Refuse that unavailable state before opening SQLite;
    // startup, never a recovery read, owns preparing and retaining it.
    for suffix in ["-wal", "-shm"] {
        let mut name = physical_path.as_os_str().to_owned();
        name.push(suffix);
        let sidecar = std::path::PathBuf::from(name);
        let metadata = std::fs::symlink_metadata(&sidecar).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                ResolutionError::Busy
            } else {
                ResolutionError::Store
            }
        })?;
        if !metadata.file_type().is_file() {
            return Err(ResolutionError::Store);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(ResolutionError::Store);
            }
        }
    }
    let mut uri = url::Url::from_file_path(&physical_path).map_err(|_| ResolutionError::Store)?;
    uri.query_pairs_mut()
        .append_pair("mode", "ro")
        .append_pair("readonly_shm", "1");
    let conn = Connection::open_with_flags(
        uri.as_str(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_URI
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(|error| classify_error(error.into()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| classify_error(error.into()))?;
    conn.execute_batch(
        "PRAGMA foreign_keys=ON; PRAGMA recursive_triggers=ON; PRAGMA temp_store=MEMORY;",
    )
    .map_err(|error| classify_error(error.into()))?;
    Ok(conn)
}

pub fn readiness(home: &std::path::Path) -> Result<super::ResolutionHealth, ResolutionError> {
    let conn = open_recovery_read_only(home)?;
    let state = read_authority(&conn)?;
    check_authority(&conn, &state.id)?;
    validate_schema(&conn)?;
    validate_retained(&conn)?;
    Ok(super::ResolutionHealth {
        authority_id: state.id,
        contract: CONTRACT,
        retention: "indefinite",
    })
}

pub fn lookup(
    home: &std::path::Path,
    request: &ResolutionRequest,
) -> Result<ResolutionData, ResolutionError> {
    let conn = open_recovery_read_only(home)?;
    let data = read_exact(&conn, request)?;
    if data.disposition != Disposition::Unknown {
        // Sync existing committed bytes and names only: no SQL write,
        // checkpoint, migration, timestamp, or admission lock is created.
        // A prior response may have been lost after COMMIT but before its
        // checked namespace barrier. Read-only replay cannot bypass it.
        crate::store::sync_wal(&home.join("coven.sqlite3")).map_err(classify_error)?;
        crate::durable_fs::sync_parent(&home.join("coven.sqlite3")).map_err(classify_error)?;
        crate::durable_fs::sync_parent(home).map_err(classify_error)?;
    }
    Ok(data)
}

fn validate_session_status(status: &str) -> Result<(), ResolutionError> {
    if matches!(
        status,
        "created" | "running" | "idle" | "completed" | "failed" | "killed" | "orphaned"
    ) {
        Ok(())
    } else {
        Err(ResolutionError::Store)
    }
}

/// All row selection, status observations and cursor bounds share one read
/// snapshot. No admission lock, schema initialization or logical write occurs.
pub fn query(conn: &Connection, request: &QueryRequest) -> Result<QueryPage, ResolutionError> {
    if conn.is_autocommit() {
        let tx = conn
            .unchecked_transaction()
            .map_err(|_| ResolutionError::Store)?;
        let page = query_snapshot(&tx, request)?;
        tx.commit().map_err(|_| ResolutionError::Store)?;
        Ok(page)
    } else {
        query_snapshot(conn, request)
    }
}

fn query_snapshot(conn: &Connection, request: &QueryRequest) -> Result<QueryPage, ResolutionError> {
    check_authority(conn, &request.expected_authority_id)?;
    retained_page(conn, request)
}

fn retained_page(conn: &Connection, request: &QueryRequest) -> Result<QueryPage, ResolutionError> {
    let state = read_authority(conn)?;
    if !(1..=100).contains(&request.limit) {
        return Err(ResolutionError::Invalid("limit"));
    }
    let maximum: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(sequence),0) FROM adoption_resolution_entries",
            [],
            |row| row.get(0),
        )
        .map_err(|_| ResolutionError::Store)?;
    let (high_water, after) = match &request.cursor {
        Some(cursor) => super::cursor::decode_cursor(&state, &request.selector, cursor)?,
        None => (maximum, 0),
    };
    if high_water > maximum {
        // An authenticated position beyond retained history indicates lost
        // evidence, not an exhausted scan or an invitation to start again.
        return Err(ResolutionError::Store);
    }
    validate_retained(conn)?;
    let selector = &request.selector;
    let mut statement = conn
        .prepare(
            "SELECT sequence,source_kind,source_id FROM adoption_resolution_entries
         WHERE principal_ref=?1 AND project_digest=?2 AND graph_id=?3
         AND (?4 IS NULL OR parent_session_id=?4) AND sequence>?5 AND sequence<=?6
         ORDER BY sequence LIMIT ?7",
        )
        .map_err(|_| ResolutionError::Store)?;
    let rows = statement
        .query_map(
            params![
                selector.principal_ref,
                selector.project_digest,
                selector.graph_id,
                selector.parent_session_id,
                after,
                high_water,
                i64::from(request.limit) + 1
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .map_err(|_| ResolutionError::Store)?;
    let entries = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| ResolutionError::Store)?;
    let more = entries.len() > request.limit as usize;
    let mut items = Vec::with_capacity(entries.len().min(request.limit as usize));
    let mut last = after;
    for (sequence, kind, id) in entries.into_iter().take(request.limit as usize) {
        let item = match kind.as_str() {
            "adoption" => {
                let record = crate::store::load_request_adoption_by_id(conn, &id)
                    .map_err(|_| ResolutionError::Store)?
                    .ok_or(ResolutionError::Store)?;
                if record.operation != RequestAdoptionOperation::Launch {
                    return Err(ResolutionError::Store);
                }
                let value = super::parse_unique_value(&record.execution_binding_json)
                    .map_err(|_| ResolutionError::Store)?;
                let binding =
                    crate::execution_binding::parse(&value).map_err(|_| ResolutionError::Store)?;
                let adoption = match (record.adoption_key, record.contract) {
                    (Some(key), Some(contract)) => Some(crate::request_adoption::RequestAdoption {
                        contract,
                        key,
                        request_digest: record.request_digest,
                    }),
                    (None, None) => None,
                    _ => return Err(ResolutionError::Store),
                };
                let evidence = if adoption.is_some() {
                    let session = crate::store::get_session(conn, &record.session_id)
                        .map_err(|_| ResolutionError::Store)?
                        .ok_or(ResolutionError::Store)?;
                    validate_session_status(&session.status)?;
                    Some(AdoptionEvidence {
                        operation: "launch",
                        session_id: record.session_id,
                        adopted_at: record.adopted_at,
                        session_status: session.status,
                        delivery: "not_asserted",
                    })
                } else {
                    None
                };
                QueryItem {
                    execution_binding: binding,
                    request_adoption: adoption,
                    disposition: if evidence.is_some() {
                        Disposition::Adopted
                    } else {
                        Disposition::Unknown
                    },
                    adoption: evidence,
                    fence: None,
                }
            }
            "exclusion" => {
                let fence = read_fence_id(conn, &id)?;
                if fence.request.operation != RequestAdoptionOperation::Launch {
                    return Err(ResolutionError::Store);
                }
                QueryItem {
                    execution_binding: fence.request.execution_binding,
                    request_adoption: Some(fence.request.request_adoption),
                    disposition: Disposition::ProvenNotAdopted,
                    adoption: None,
                    fence: Some(fence.evidence),
                }
            }
            _ => return Err(ResolutionError::Store),
        };
        // Never trust projected index values over their immutable source.
        let b = &item.execution_binding;
        if b.principal_ref != selector.principal_ref
            || b.project_digest != selector.project_digest
            || b.graph_id != selector.graph_id
            || selector
                .parent_session_id
                .as_ref()
                .is_some_and(|parent| b.parent.as_ref().map(|p| &p.session_id) != Some(parent))
        {
            return Err(ResolutionError::Store);
        }
        last = sequence;
        items.push(item);
    }
    let next_cursor = if more {
        Some(super::cursor::encode_cursor(
            &state, selector, high_water, last,
        )?)
    } else {
        None
    };
    Ok(QueryPage {
        contract: CONTRACT,
        authority_id: state.id,
        items,
        next_cursor,
    })
}

pub fn query_home(
    home: &std::path::Path,
    request: &QueryRequest,
) -> Result<QueryPage, ResolutionError> {
    let conn = open_recovery_read_only(home)?;
    let page = query(&conn, request)?;
    if page
        .items
        .iter()
        .any(|item| item.disposition != Disposition::Unknown)
    {
        crate::store::sync_wal(&home.join("coven.sqlite3")).map_err(classify_error)?;
        crate::durable_fs::sync_parent(&home.join("coven.sqlite3")).map_err(classify_error)?;
        crate::durable_fs::sync_parent(home).map_err(classify_error)?;
    }
    Ok(page)
}

pub fn return_or_fence(
    home: &std::path::Path,
    request: &ResolutionRequest,
    deadline: std::time::Instant,
) -> Result<ResolutionData, ResolutionError> {
    // Fail on missing/replaced authority before creating any admission locks.
    lookup(home, request)?;
    let b = &request.execution_binding;
    let scope = [
        b.principal_ref.as_str(),
        b.project_digest.as_str(),
        b.graph_id.as_str(),
        b.node_id.as_str(),
        b.attempt_id.as_str(),
    ];
    let launch = request.operation == RequestAdoptionOperation::Launch;
    let _gate = crate::adoption_gate::AdoptionGate::acquire_until(
        home,
        &request.request_adoption.key,
        launch.then_some(scope.as_slice()),
        deadline,
    )
    .map_err(|error| match error {
        crate::adoption_gate::GateAcquireError::Busy => ResolutionError::Busy,
        crate::adoption_gate::GateAcquireError::Io => ResolutionError::Store,
    })?;
    let conn = crate::store::open_existing_store_writable(&home.join("coven.sqlite3"))
        .map_err(classify_error)?
        .ok_or(ResolutionError::AuthorityLost)?;
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    if remaining.is_zero() {
        return Err(ResolutionError::Busy);
    }
    conn.busy_timeout(remaining.min(std::time::Duration::from_secs(5)))
        .map_err(|_| ResolutionError::Store)?;
    crate::store::durable_transaction(&conn, || {
        if std::time::Instant::now() >= deadline {
            return Err(ResolutionError::Busy.into());
        }
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let resolution = commit_absent_fence(&conn, request, &now)?;
        #[cfg(all(test, unix))]
        crate::adoption_resolution::faults::pause(
            crate::adoption_resolution::faults::FaultBoundary::BeforeFenceCommit,
        );
        // Force a FULL commit on exact retry too. A prior COMMIT may have lost
        // its directory barrier; old O3 evidence may predate FULL commits.
        crate::store::durable_barrier(&conn)?;
        Ok(resolution)
    })
    .map_err(classify_error)
}

/// A mutation can consult exclusions without inventing a pre-dispatch pin for
/// legacy O3 callers. Its retained replay/conflict checks run before this.
pub fn exclusion_denial(
    conn: &Connection,
    operation: RequestAdoptionOperation,
    session_id: Option<&str>,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<Option<ResolutionError>, ResolutionError> {
    let exists: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='adoption_exclusions')", [], |row| row.get(0)).map_err(|_| ResolutionError::Store)?;
    if !exists {
        return Ok(None);
    } // Pre-O4 migration, before any exclusion exists.
    let id: Option<String> = conn
        .query_row(
            "SELECT id FROM adoption_exclusions WHERE adoption_key=?1",
            [&adoption.key],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| ResolutionError::Store)?;
    if let Some(id) = id {
        let retained = read_fence_id(conn, &id)?;
        let incoming = ResolutionRequest {
            expected_authority_id: retained.request.expected_authority_id.clone(),
            operation,
            session_id: session_id.map(str::to_owned),
            execution_binding: binding.clone(),
            request_adoption: adoption.clone(),
        };
        return Ok(Some(if incoming == retained.request {
            ResolutionError::Fenced
        } else {
            ResolutionError::Conflict("requestAdoption.key")
        }));
    }
    if operation == RequestAdoptionOperation::Launch {
        let occupied: bool=conn.query_row("SELECT EXISTS(SELECT 1 FROM adoption_exclusions WHERE operation='launch' AND principal_ref=?1 AND project_digest=?2 AND graph_id=?3 AND node_id=?4 AND attempt_id=?5)",params![binding.principal_ref,binding.project_digest,binding.graph_id,binding.node_id,binding.attempt_id],|row|row.get(0)).map_err(|_|ResolutionError::Store)?;
        if occupied {
            return Ok(Some(ResolutionError::Conflict(
                "executionBinding.attemptId",
            )));
        }
    }
    Ok(None)
}

// A migrated row can survive intact without proving continuity. Exercise the
// retained row decoders inside a single read transaction, with both public
// entry points still refusing before and after the inspection.
#[cfg(test)]
pub(super) fn assert_quarantined_evidence(
    conn: &Connection,
    request: &ResolutionRequest,
    discovery: &QueryRequest,
    session: Option<&str>,
) -> anyhow::Result<()> {
    let tx = conn.unchecked_transaction()?;
    let changes = tx.total_changes();
    assert!(!read_authority(&tx)?.continuity_ready);
    assert_eq!(
        read_exact(&tx, request),
        Err(ResolutionError::AuthorityLost)
    );
    assert_eq!(query(&tx, discovery), Err(ResolutionError::AuthorityLost));
    let page = retained_page(&tx, discovery)?;
    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.execution_binding, request.execution_binding);
    assert!(page.next_cursor.is_none() && item.fence.is_none());
    let exact = retained_exact(&tx, request);
    if let Some(session) = session {
        let data = exact?;
        assert_eq!(
            item.request_adoption.as_ref(),
            Some(&request.request_adoption)
        );
        assert_eq!(item.disposition, Disposition::Adopted);
        assert_eq!(data.disposition, Disposition::Adopted);
        assert_eq!(data.adoption, item.adoption);
        let adoption = data.adoption.unwrap();
        assert_eq!(adoption.session_id, session);
        assert_eq!(adoption.operation, "launch");
        assert_eq!(adoption.delivery, "not_asserted");
        assert!(data.fence.is_none());
    } else {
        assert!(item.request_adoption.is_none() && item.adoption.is_none());
        assert_eq!(item.disposition, Disposition::Unknown);
        assert_eq!(exact, Err(ResolutionError::Unknown));
    }
    assert_eq!(
        read_exact(&tx, request),
        Err(ResolutionError::AuthorityLost)
    );
    assert_eq!(query(&tx, discovery), Err(ResolutionError::AuthorityLost));
    assert_eq!(tx.total_changes(), changes);
    tx.commit()?;
    Ok(())
}
