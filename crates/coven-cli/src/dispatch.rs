//! Familiar dispatch admission: `POST /api/v1/dispatched-sessions` (#2095).
//!
//! A dispatch is one familiar asking the daemon to launch another in a project
//! root. The daemon authenticates the transport (owner-local IPC), enforces
//! the requested permission mode itself, and holds the canonical project root
//! for the launched session. Who may dispatch whom is the client's decision:
//! `callerFamiliarId` is attribution, not delegation authority.
//!
//! A reservation is active exactly while its session is. The conflict check,
//! the reservation and the session row commit in one `IMMEDIATE` transaction,
//! so a reservation never exists without its session, and exit, kill and a
//! failed start release the root through the status write those paths already
//! make. An `orphaned` dispatch session keeps its root until its status
//! settles or the owner releases it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    api::SessionLaunch,
    api_response::{api_error, json_response, ApiResponse},
    api_routes::{normalize_api_route, split_path_query, ApiRoute},
    automations::contract::canonical_json::sha256_hex,
    harness::{HarnessLaunchMode, LaunchPolicy, Permission},
    maintenance_gate::{GateError, MaintenanceGate, WriterLease},
    request_authority::RequestAuthority,
    session_launch, store,
};

pub(crate) const ROUTE: &str = "/dispatched-sessions";

/// One row per dispatched session. `released_at` is set only by the owner's
/// explicit release; every other release is the session leaving an active
/// status.
pub(crate) const DISPATCH_RESERVATIONS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS dispatch_reservations (
    session_id TEXT PRIMARY KEY,
    request_id TEXT NOT NULL UNIQUE,
    request_digest TEXT NOT NULL,
    caller_familiar_id TEXT NOT NULL,
    familiar_id TEXT NOT NULL,
    permission TEXT NOT NULL,
    project_root TEXT NOT NULL,
    reserved_at TEXT NOT NULL,
    released_at TEXT
);
";

/// The largest request the route parses. The prompt bound below is the
/// largest member; the rest fit well inside the remainder.
const MAX_BODY_BYTES: usize = 1_048_576;
const MAX_PROMPT_BYTES: usize = 1_000_000;

/// Session statuses that hold a root. An ordinary `orphaned` session does
/// not: the daemon lost that process at a restart and nothing settles the row
/// afterwards, so counting it would close a root after every restart.
const ACTIVE_SESSION_STATUSES: &str = "'created', 'running'";
/// A dispatched session also holds its root while `orphaned` (decision D4).
const ACTIVE_DISPATCH_STATUSES: &str = "'created', 'running', 'orphaned'";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DispatchRequest {
    request_id: String,
    caller_familiar_id: String,
    familiar_id: String,
    project_root: String,
    permission: String,
    harness: String,
    launch_mode: String,
    prompt: String,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// What a session record reports about the dispatch that launched it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Attribution {
    pub request_id: String,
    pub caller_familiar_id: String,
    pub permission: String,
    pub reserved_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub released_at: Option<String>,
}

/// A session record with its dispatch attribution, in the record's own
/// member order followed by `dispatch`.
#[derive(Serialize)]
pub(crate) struct DispatchedSession<'a> {
    #[serde(flatten)]
    pub session: &'a store::SessionRecord,
    pub dispatch: Attribution,
}

pub(crate) fn is_route(method: &str, path: &str) -> bool {
    let (route, _) = split_path_query(path);
    method == "POST"
        && matches!(normalize_api_route(route), ApiRoute::Route(route) if route == ROUTE)
}

/// Refusals that need no body, so the transport can answer before reading it.
pub(crate) fn preflight(
    authority: RequestAuthority,
    body_bytes: usize,
) -> Result<Option<ApiResponse>> {
    if !authority.allows_session_launch_policy() {
        return api_error(
            403,
            "forbidden",
            "Dispatched sessions require the owner-gated local IPC transport.",
            None,
        )
        .map(Some);
    }
    if body_bytes > MAX_BODY_BYTES {
        return invalid_request("Dispatch request exceeds the 1048576-byte limit.").map(Some);
    }
    Ok(None)
}

pub(crate) fn invalid_request(message: &str) -> Result<ApiResponse> {
    api_error(400, "invalid_request", message, None)
}

fn permission_unsupported(harness: &str, permission: &str) -> Result<ApiResponse> {
    api_error(
        400,
        "dispatch_permission_unsupported",
        "The harness cannot enforce the requested permission. Nothing was reserved or started.",
        Some(json!({ "harness": harness, "permission": permission })),
    )
}

/// The dispatch attribution of `session_id`, if a dispatch launched it.
pub(crate) fn attribution(conn: &Connection, session_id: &str) -> Result<Option<Attribution>> {
    conn.query_row(
        "SELECT request_id, caller_familiar_id, permission, reserved_at, released_at
         FROM dispatch_reservations WHERE session_id = ?1",
        params![session_id],
        |row| {
            Ok(Attribution {
                request_id: row.get(0)?,
                caller_familiar_id: row.get(1)?,
                permission: row.get(2)?,
                reserved_at: row.get(3)?,
                released_at: row.get(4)?,
            })
        },
    )
    .optional()
    .context("failed to read dispatch attribution")
}

/// The identity of a directory, so two spellings of one directory compare
/// equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirId {
    volume: u64,
    file: u128,
}

#[cfg(unix)]
fn dir_id(path: &Path) -> Option<DirId> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_dir().then(|| DirId {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

#[cfg(windows)]
fn dir_id(path: &Path) -> Option<DirId> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_INFO,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    if !path.is_dir() {
        return None;
    }
    // Backup semantics are what let a directory be opened at all; no access
    // right is requested because only its identity is read.
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: `file` owns a valid handle and `info` is a correctly sized,
    // writable FILE_ID_INFO buffer that remains alive for the call.
    let result = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as _,
            FileIdInfo,
            std::ptr::addr_of_mut!(info).cast(),
            u32::try_from(std::mem::size_of::<FILE_ID_INFO>())
                .expect("FILE_ID_INFO size fits in u32"),
        )
    };
    if result == 0 {
        return None;
    }
    let file_id = u128::from_le_bytes(info.FileId.Identifier);
    (file_id != 0 && file_id != u128::MAX).then_some(DirId {
        volume: info.VolumeSerialNumber,
        file: file_id,
    })
}

#[cfg(not(any(unix, windows)))]
fn dir_id(_path: &Path) -> Option<DirId> {
    None
}

/// The identities of `path` and of each directory above it that exists.
fn identity_chain(path: &Path) -> Vec<DirId> {
    path.ancestors().filter_map(dir_id).collect()
}

/// A canonical project root with the identities needed to compare it.
struct RootKey {
    canonical: PathBuf,
    id: Option<DirId>,
    chain: Vec<DirId>,
}

impl RootKey {
    fn new(canonical: PathBuf) -> Self {
        let id = dir_id(&canonical);
        let chain = identity_chain(&canonical);
        Self {
            canonical,
            id,
            chain,
        }
    }

    /// Two roots conflict when they are the same directory or one contains
    /// the other. Paths are compared first; identities then catch a second
    /// spelling of the same directory or of a containing one.
    fn conflicts_with(&self, other: &Path) -> bool {
        if other == self.canonical
            || self.canonical.starts_with(other)
            || other.starts_with(&self.canonical)
        {
            return true;
        }
        if dir_id(other).is_some_and(|other_id| self.chain.contains(&other_id)) {
            return true;
        }
        self.id
            .is_some_and(|id| identity_chain(other).contains(&id))
    }
}

/// The session holding a root that conflicts with a new dispatch.
struct Holder {
    session_id: String,
    request_id: Option<String>,
}

fn conflicting_holder(conn: &Connection, root: &RootKey) -> Result<Option<Holder>> {
    let mut holds = conn.prepare(&format!(
        "SELECT r.session_id, r.request_id, r.project_root
         FROM dispatch_reservations r
         JOIN sessions s ON s.id = r.session_id
         WHERE r.released_at IS NULL AND s.status IN ({ACTIVE_DISPATCH_STATUSES})
         ORDER BY r.reserved_at, r.session_id"
    ))?;
    let holds = holds
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (session_id, request_id, project_root) in holds {
        if root.conflicts_with(Path::new(&project_root)) {
            return Ok(Some(Holder {
                session_id,
                request_id: Some(request_id),
            }));
        }
    }
    let mut sessions = conn.prepare(&format!(
        "SELECT id, project_root FROM sessions
         WHERE status IN ({ACTIVE_SESSION_STATUSES})
         ORDER BY created_at, id"
    ))?;
    let sessions = sessions
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (session_id, project_root) in sessions {
        if root.conflicts_with(Path::new(&project_root)) {
            return Ok(Some(Holder {
                session_id,
                request_id: None,
            }));
        }
    }
    Ok(None)
}

fn root_reserved(holder: &Holder) -> Result<ApiResponse> {
    let mut details = json!({ "sessionId": holder.session_id });
    if let Some(request_id) = &holder.request_id {
        details["requestId"] = json!(request_id);
    }
    api_error(
        409,
        "project_root_reserved",
        "The project root conflicts with an active reservation or session. Nothing was reserved or started.",
        Some(details),
    )
}

/// An ordinary launch named a root that a dispatch holds. Raised by the
/// store when the session row is inserted, so no launch path can skip it.
#[derive(Debug)]
pub(crate) struct RootReserved {
    pub(crate) session_id: String,
    pub(crate) request_id: String,
}

impl std::fmt::Display for RootReserved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the project root is reserved by dispatched session {} (request {}); nothing was started",
            self.session_id, self.request_id
        )
    }
}

impl std::error::Error for RootReserved {}

/// Refuses a session entering an active status in a root a dispatch holds.
///
/// With no active reservation this is one indexed read and touches no
/// directory, which is what keeps every launch outside dispatch unchanged.
/// The caller runs it in the transaction that inserts the row.
pub(crate) fn ensure_root_unreserved(
    conn: &Connection,
    record: &store::SessionRecord,
) -> Result<()> {
    if !matches!(record.status.as_str(), "created" | "running") {
        return Ok(());
    }
    let mut holds = conn.prepare(&format!(
        "SELECT r.session_id, r.request_id, r.project_root
         FROM dispatch_reservations r
         JOIN sessions s ON s.id = r.session_id
         WHERE r.released_at IS NULL AND s.status IN ({ACTIVE_DISPATCH_STATUSES})
           AND r.session_id <> ?1
         ORDER BY r.reserved_at, r.session_id"
    ))?;
    let holds = holds
        .query_map(params![record.id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if holds.is_empty() {
        return Ok(());
    }
    // Launch paths store a canonical root already; canonicalizing again
    // covers the ones that store the path as it was given.
    let given = Path::new(&record.project_root);
    let root = RootKey::new(std::fs::canonicalize(given).unwrap_or_else(|_| given.to_path_buf()));
    for (session_id, request_id, project_root) in holds {
        if root.conflicts_with(Path::new(&project_root)) {
            return Err(RootReserved {
                session_id,
                request_id,
            }
            .into());
        }
    }
    Ok(())
}

/// Turns the store's refusal into `409 project_root_reserved`; any other
/// outcome passes through untouched.
pub(crate) fn or_reserved<T>(result: Result<T>) -> Result<std::result::Result<T, ApiResponse>> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(error) => match error.downcast_ref::<RootReserved>() {
            Some(reserved) => root_reserved(&Holder {
                session_id: reserved.session_id.clone(),
                request_id: Some(reserved.request_id.clone()),
            })
            .map(Err),
            None => Err(error),
        },
    }
}

/// The earlier use of a `requestId`: its session and the digest of the
/// request that created it.
fn prior_use(conn: &Connection, request_id: &str) -> Result<Option<(String, String)>> {
    conn.query_row(
        "SELECT session_id, request_digest FROM dispatch_reservations WHERE request_id = ?1",
        params![request_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .context("failed to read dispatch request")
}

/// Answers a repeated `requestId` without launching: the original session for
/// the same request, a conflict for a different one.
fn replay_response(
    conn: &Connection,
    request_id: &str,
    digest: &str,
) -> Result<Option<ApiResponse>> {
    let Some((session_id, stored_digest)) = prior_use(conn, request_id)? else {
        return Ok(None);
    };
    let conflict = |message: &str| {
        api_error(
            409,
            "dispatch_request_conflict",
            message,
            Some(json!({ "requestId": request_id })),
        )
        .map(Some)
    };
    if stored_digest != digest {
        return conflict("requestId was already used with a different request.");
    }
    let (Some(session), Some(dispatch)) = (
        store::get_session(conn, &session_id)?,
        attribution(conn, &session_id)?,
    ) else {
        return conflict("requestId was already used and its session no longer exists.");
    };
    json_response(
        200,
        &DispatchedSession {
            session: &session,
            dispatch,
        },
    )
    .map(Some)
}

fn bounded(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.contains('\0')
}

fn valid_request_id(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

fn valid_familiar_id(value: &str) -> bool {
    bounded(value, 128) && value.trim() == value
}

fn parse_permission(value: &str) -> Option<Permission> {
    match value {
        "full" => Some(Permission::Full),
        "read-only" => Some(Permission::ReadOnly),
        _ => None,
    }
}

fn parse_launch_mode(value: &str) -> Option<HarnessLaunchMode> {
    match value {
        "interactive" => Some(HarnessLaunchMode::Interactive),
        "nonInteractive" => Some(HarnessLaunchMode::NonInteractive),
        "stream" => Some(HarnessLaunchMode::Stream),
        _ => None,
    }
}

fn resolve_familiar(
    coven_home: &Path,
    familiar_id: &str,
    field: &str,
) -> Result<std::result::Result<String, ApiResponse>> {
    match session_launch::resolve_familiar(coven_home, Some(familiar_id)) {
        Ok(Some(familiar)) => Ok(Ok(familiar.id)),
        Ok(None) | Err(session_launch::FamiliarError::Unknown { .. }) => api_error(
            400,
            "unknown_familiar",
            "Familiar was not found.",
            Some(json!({ "fields": [field] })),
        )
        .map(Err),
        Err(session_launch::FamiliarError::LookupFailed(error)) => {
            api_error(500, "familiar_lookup_failed", &error.to_string(), None).map(Err)
        }
    }
}

/// The same repository maintenance participation an ordinary daemon launch
/// takes: a dispatched session is a writer in its checkout like any other.
fn acquire_writer(
    project_root: &str,
    session_id: &str,
) -> Result<std::result::Result<Option<WriterLease>, ApiResponse>> {
    let acquired =
        MaintenanceGate::discover_optional(Path::new(project_root)).and_then(|gate| match gate {
            Some(gate) => gate
                .acquire_writer(format!("daemon-session-{session_id}"), "session")
                .map(Some),
            None => Ok(None),
        });
    match acquired {
        Ok(writer) => Ok(Ok(writer)),
        Err(error) => {
            let (code, details) = match error.downcast_ref::<GateError>() {
                Some(GateError::OwnerHeld(owner)) => (
                    "maintenance_locked",
                    json!({ "owner": owner, "sessionId": session_id }),
                ),
                Some(_) => (
                    "maintenance_state_invalid",
                    json!({ "sessionId": session_id }),
                ),
                None => (
                    "maintenance_gate_unavailable",
                    json!({ "sessionId": session_id }),
                ),
            };
            api_error(423, code, &error.to_string(), Some(details)).map(Err)
        }
    }
}

/// Admit and launch one dispatch. `execute` starts the process; it is the
/// same runtime entry an ordinary daemon launch uses.
pub(crate) fn launch(
    coven_home: &Path,
    body: Option<&str>,
    authority: RequestAuthority,
    execute: &mut dyn FnMut(&SessionLaunch, Option<WriterLease>) -> Result<()>,
) -> Result<ApiResponse> {
    if let Some(response) = preflight(authority, body.map_or(0, str::len))? {
        return Ok(response);
    }
    let Some(body) = body else {
        return invalid_request("Dispatch request body is required.");
    };
    let mut deserializer = serde_json::Deserializer::from_str(body);
    let request: DispatchRequest =
        match crate::session_policy::deserialize_object(&mut deserializer) {
            Ok(request) => request,
            Err(_) => return invalid_request("Dispatch request must match the closed schema."),
        };
    if deserializer.end().is_err() {
        return invalid_request("Dispatch request must contain one JSON object.");
    }
    if !valid_request_id(&request.request_id) {
        return invalid_request("requestId must be 1 to 128 characters of a-z, 0-9 or '-'.");
    }
    if !valid_familiar_id(&request.caller_familiar_id) || !valid_familiar_id(&request.familiar_id) {
        return invalid_request(
            "callerFamiliarId and familiarId must be non-empty ids without surrounding whitespace.",
        );
    }
    let title = request.title.as_deref().unwrap_or(&request.prompt);
    let model = request.model.as_deref();
    if !bounded(&request.project_root, 4096)
        || !Path::new(&request.project_root).is_absolute()
        || !bounded(&request.harness, 128)
        || !bounded(&request.prompt, MAX_PROMPT_BYTES)
        || request
            .title
            .as_deref()
            .is_some_and(|title| !bounded(title, 512) || title.trim().is_empty())
        || model.is_some_and(|model| !bounded(model, 256) || model.trim() != model)
    {
        return invalid_request("Dispatch request fields violate the dispatch contract.");
    }
    let Some(launch_mode) = parse_launch_mode(&request.launch_mode) else {
        return invalid_request("launchMode must be `interactive`, `nonInteractive`, or `stream`.");
    };
    let Some(permission) = parse_permission(&request.permission) else {
        return permission_unsupported(&request.harness, &request.permission);
    };
    // A configured harness is required before its sandbox mapping can be
    // read; an unknown one keeps the ordinary launch's `invalid_request`.
    let spec = match session_launch::validate_harness(
        &request.harness,
        session_launch::HarnessCheck::Configured,
    ) {
        Ok(spec) => spec,
        Err(error) => return invalid_request(&error.to_string()),
    };
    if spec.sandbox_args(permission).is_empty() {
        return permission_unsupported(&request.harness, &request.permission);
    }
    let paths = match session_launch::resolve_launch_paths(Path::new(&request.project_root), None) {
        Ok(paths) => paths,
        Err(_) => return invalid_request("projectRoot must be an existing directory."),
    };
    if !paths.project_root.is_dir() {
        return invalid_request("projectRoot must be an existing directory.");
    }
    let project_root = paths.project_root.to_string_lossy().into_owned();
    let caller =
        match resolve_familiar(coven_home, &request.caller_familiar_id, "callerFamiliarId")? {
            Ok(id) => id,
            Err(response) => return Ok(response),
        };
    let familiar = match resolve_familiar(coven_home, &request.familiar_id, "familiarId")? {
        Ok(id) => id,
        Err(response) => return Ok(response),
    };
    if caller == familiar {
        return invalid_request("callerFamiliarId and familiarId must name different familiars.");
    }
    // The digest covers what was admitted, in a fixed order, so a retried
    // request is recognized by content rather than by its byte spelling.
    let digest = sha256_hex(
        serde_json::to_string(&(
            &request.request_id,
            &caller,
            &familiar,
            &project_root,
            permission.as_str(),
            &request.harness,
            &request.launch_mode,
            model,
            &request.prompt,
            title,
        ))
        .context("failed to serialize dispatch request digest")?
        .as_bytes(),
    );

    let mut conn = store::open_store(&crate::api::store_path(coven_home))?;
    // Answer a repeated request before taking the maintenance gate: a caller
    // asking whether its launch happened is owed that answer during
    // maintenance too.
    if let Some(response) = replay_response(&conn, &request.request_id, &digest)? {
        return Ok(response);
    }

    let launch = SessionLaunch {
        id: uuid::Uuid::new_v4().to_string(),
        project_root: project_root.clone(),
        cwd: paths.cwd.to_string_lossy().into_owned(),
        harness: request.harness.clone(),
        model: model.map(ToOwned::to_owned),
        launch_mode,
        launch_policy: Some(LaunchPolicy::EnforcedPermission(permission)),
        prompt: request.prompt.clone(),
        title: title.to_owned(),
        conversation: None,
        conversation_id: None,
        familiar_id: Some(familiar.clone()),
        caller_familiar_id: Some(caller.clone()),
    };
    let writer = match acquire_writer(&launch.project_root, &launch.id)? {
        Ok(writer) => writer,
        Err(response) => return Ok(response),
    };
    let root = RootKey::new(paths.project_root);
    let now = crate::api::current_timestamp();
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: launch.id.clone(),
        project_root: launch.project_root.clone(),
        harness: launch.harness.clone(),
        title: launch.title.clone(),
        status: "running".to_string(),
        now: now.clone(),
        conversation_id: None,
        familiar_id: Some(familiar.clone()),
        execution_binding: None,
        labels: Vec::new(),
        visibility: None,
    });
    let dispatch = Attribution {
        request_id: request.request_id.clone(),
        caller_familiar_id: caller.clone(),
        permission: permission.as_str().to_owned(),
        reserved_at: now,
        released_at: None,
    };
    {
        // One write transaction decides admission: a concurrent dispatch
        // either committed before this one began, and is seen below, or
        // begins after this one commits, and sees this reservation.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if let Some(response) = replay_response(&tx, &request.request_id, &digest)? {
            return Ok(response);
        }
        if let Some(holder) = conflicting_holder(&tx, &root)? {
            return root_reserved(&holder);
        }
        store::insert_session(&tx, &record)?;
        tx.execute(
            "INSERT INTO dispatch_reservations (
                session_id, request_id, request_digest, caller_familiar_id, familiar_id,
                permission, project_root, reserved_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id,
                dispatch.request_id,
                digest,
                dispatch.caller_familiar_id,
                familiar,
                dispatch.permission,
                record.project_root,
                dispatch.reserved_at,
            ],
        )
        .context("failed to record dispatch reservation")?;
        tx.commit()?;
    }
    if let Err(error) = execute(&launch, writer) {
        // As for an ordinary launch: mark the row failed unless the runtime
        // kept ownership or a cancellation already decided it. The failed
        // status is what releases the root.
        let ownership_retained = error
            .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
            .is_some();
        if !ownership_retained {
            let _ = store::update_session_status_if_current(
                &conn,
                &record.id,
                "running",
                "failed",
                None,
                &crate::api::current_timestamp(),
            )?;
        }
        return api_error(
            500,
            "launch_failed",
            &error.to_string(),
            Some(json!({ "sessionId": record.id })),
        );
    }
    // Best-effort, as for an ordinary delegated launch.
    if let Err(_err) = crate::coven_calls::emit_running(
        coven_home,
        &caller,
        &familiar,
        &launch.prompt,
        Some(record.id.as_str()),
    ) {
        eprintln!("[coven-calls] warn: failed to record delegation: {_err}");
    }
    json_response(
        201,
        &DispatchedSession {
            session: &record,
            dispatch,
        },
    )
}

/// What the owner's release of a dispatched session's root did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Release {
    /// The session was orphaned and held its root; it no longer does.
    Released,
    /// The owner had released it before.
    AlreadyReleased,
    /// The session settled on its own, which had already freed the root.
    NotHolding,
}

/// Releases the root of an orphaned dispatched session on the owner's word.
///
/// An orphaned session is one the daemon lost at a restart or a liveness
/// sweep. It keeps its root because its process may still be writing, and
/// nothing settles its status afterwards. A session that is still `created`
/// or `running` is refused: killing it is what releases a live hold.
pub(crate) fn release(conn: &Connection, session_id: &str, now: &str) -> Result<Release> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    let held: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT s.status, r.released_at
             FROM dispatch_reservations r
             JOIN sessions s ON s.id = r.session_id
             WHERE r.session_id = ?1",
            params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .context("failed to read dispatch reservation")?;
    let Some((status, released_at)) = held else {
        anyhow::bail!(
            "session `{session_id}` was not dispatched, so it holds no project root reservation"
        );
    };
    if released_at.is_some() {
        return Ok(Release::AlreadyReleased);
    }
    match status.as_str() {
        "orphaned" => {
            tx.execute(
                "UPDATE dispatch_reservations SET released_at = ?2
                 WHERE session_id = ?1 AND released_at IS NULL",
                params![session_id, now],
            )
            .context("failed to release dispatch reservation")?;
            tx.commit()?;
            Ok(Release::Released)
        }
        "created" | "running" => anyhow::bail!(
            "dispatched session `{session_id}` is still {status}; kill it with `coven kill {session_id}` to release its project root"
        ),
        _ => Ok(Release::NotHolding),
    }
}

/// Holds `root` with a dispatch that starts nothing, for tests of the launch
/// paths that must refuse it. Returns the dispatched session's id.
#[cfg(test)]
pub(crate) fn hold_for_tests(
    coven_home: &Path,
    root: &Path,
    request_id: &str,
    caller: &str,
    familiar: &str,
) -> Result<String> {
    let body = json!({
        "requestId": request_id,
        "callerFamiliarId": caller,
        "familiarId": familiar,
        "projectRoot": root,
        "permission": "read-only",
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "Hold the root."
    });
    let response = launch(
        coven_home,
        Some(&body.to_string()),
        RequestAuthority::OwnerLocalIpc,
        &mut |_, _| Ok(()),
    )?;
    anyhow::ensure!(
        response.status == 201,
        "dispatch was not admitted: {}",
        response.body
    );
    let session: serde_json::Value = serde_json::from_str(&response.body)?;
    Ok(session["id"]
        .as_str()
        .context("dispatched session id")?
        .to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        temp: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let temp = tempfile::tempdir()?;
            std::fs::create_dir(temp.path().join("home"))?;
            std::fs::write(
                temp.path().join("home").join("familiars.toml"),
                r#"
[[familiar]]
id = "nova"
display_name = "Nova"
role = "Coordination"
description = "Plans and delegates."

[[familiar]]
id = "cody"
display_name = "Cody"
role = "Engineering"
description = "Builds."
"#,
            )?;
            Ok(Self { temp })
        }

        fn home(&self) -> PathBuf {
            self.temp.path().join("home")
        }

        fn root(&self, name: &str) -> Result<PathBuf> {
            let root = self.temp.path().join(name);
            std::fs::create_dir_all(&root)?;
            Ok(root)
        }

        fn conn(&self) -> Result<Connection> {
            store::open_store(&crate::api::store_path(&self.home()))
        }

        fn request(&self, request_id: &str, root: &Path) -> Value {
            json!({
                "requestId": request_id,
                "callerFamiliarId": "nova",
                "familiarId": "cody",
                "projectRoot": root,
                "permission": "read-only",
                "harness": "codex",
                "launchMode": "nonInteractive",
                "prompt": "Review the change."
            })
        }

        /// Sends one dispatch over owner-local IPC with a runtime that
        /// records each launch and starts nothing.
        fn send(&self, body: &Value) -> Result<(ApiResponse, Vec<SessionLaunch>)> {
            self.send_as(body, RequestAuthority::OwnerLocalIpc)
        }

        fn send_as(
            &self,
            body: &Value,
            authority: RequestAuthority,
        ) -> Result<(ApiResponse, Vec<SessionLaunch>)> {
            let mut launches = Vec::new();
            let response = launch(
                &self.home(),
                Some(&body.to_string()),
                authority,
                &mut |launch, _writer| {
                    launches.push(launch.clone());
                    Ok(())
                },
            )?;
            Ok((response, launches))
        }

        fn set_status(&self, session_id: &str, status: &str) -> Result<()> {
            let changed = self.conn()?.execute(
                "UPDATE sessions SET status = ?2 WHERE id = ?1",
                params![session_id, status],
            )?;
            assert_eq!(changed, 1, "session {session_id} exists");
            Ok(())
        }

        fn insert_ordinary_session(&self, id: &str, root: &str, status: &str) -> Result<()> {
            let record = session_launch::new_session_record(session_launch::NewSessionParams {
                id: id.to_owned(),
                project_root: root.to_owned(),
                harness: "codex".to_owned(),
                title: "ordinary".to_owned(),
                status: status.to_owned(),
                now: crate::api::current_timestamp(),
                conversation_id: None,
                familiar_id: None,
                execution_binding: None,
                labels: Vec::new(),
                visibility: None,
            });
            store::insert_session(&self.conn()?, &record)
        }

        /// `POST /api/v1/sessions`, the ordinary daemon launch, with a
        /// runtime that starts nothing.
        fn post_session(&self, root: &Path) -> Result<ApiResponse> {
            crate::api::handle_request_with_runtime(
                "POST",
                "/api/v1/sessions",
                &self.home(),
                None,
                Some(
                    &json!({ "projectRoot": root, "harness": "codex", "prompt": "hello" })
                        .to_string(),
                ),
                &crate::api::NoopSessionRuntime,
            )
        }

        /// `POST /api/v1/sessions/external`, a session started outside the
        /// daemon registering itself as running.
        fn register_external(&self, id: &str, root: &Path) -> Result<ApiResponse> {
            crate::api::handle_request_with_body(
                "POST",
                "/api/v1/sessions/external",
                &self.home(),
                None,
                Some(&json!({ "id": id, "projectRoot": root, "harness": "engine" }).to_string()),
            )
        }

        fn assert_reserved(&self, response: &ApiResponse, holder: &str, request_id: &str) {
            assert_eq!(response.status, 409, "{}", response.body);
            assert_eq!(error_code(response), "project_root_reserved");
            let details = &body(response)["error"]["details"];
            assert_eq!(details["sessionId"], holder);
            assert_eq!(details["requestId"], request_id);
        }

        fn session_count(&self) -> Result<i64> {
            Ok(self
                .conn()?
                .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?)
        }
    }

    fn body(response: &ApiResponse) -> Value {
        serde_json::from_str(&response.body).expect("response is JSON")
    }

    fn error_code(response: &ApiResponse) -> String {
        body(response)["error"]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn session_id(response: &ApiResponse) -> String {
        body(response)["id"]
            .as_str()
            .expect("session id")
            .to_owned()
    }

    #[test]
    fn a_dispatch_launches_under_the_enforced_permission_and_records_who_asked() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (response, launches) = fixture.send(&fixture.request("req-1", &root))?;

        assert_eq!(response.status, 201, "{}", response.body);
        assert_eq!(launches.len(), 1);
        let launch = &launches[0];
        assert_eq!(
            launch.launch_policy,
            Some(LaunchPolicy::EnforcedPermission(Permission::ReadOnly))
        );
        assert_eq!(launch.familiar_id.as_deref(), Some("cody"));
        assert_eq!(launch.caller_familiar_id.as_deref(), Some("nova"));
        assert_eq!(launch.launch_mode, HarnessLaunchMode::NonInteractive);
        let canonical = crate::project::canonical_project_root(&root)?;
        assert_eq!(Path::new(&launch.project_root), canonical);
        assert_eq!(launch.cwd, launch.project_root);

        let created = body(&response);
        assert_eq!(created["status"], "running");
        assert_eq!(created["familiar_id"], "cody");
        assert_eq!(created["dispatch"]["requestId"], "req-1");
        assert_eq!(created["dispatch"]["callerFamiliarId"], "nova");
        assert_eq!(created["dispatch"]["permission"], "read-only");
        assert!(created["dispatch"]["reservedAt"].is_string());
        assert!(created["dispatch"].get("releasedAt").is_none());

        // The session read reports the same attribution.
        let read = crate::api::handle_request(
            "GET",
            &format!("/sessions/{}", launch.id),
            &fixture.home(),
            None,
        )?;
        assert_eq!(read.status, 200);
        assert_eq!(body(&read)["dispatch"], created["dispatch"]);
        Ok(())
    }

    #[test]
    fn a_session_that_was_not_dispatched_reads_exactly_as_before() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        fixture.insert_ordinary_session("ordinary", &root.to_string_lossy(), "completed")?;
        let record = store::get_session(&fixture.conn()?, "ordinary")?.expect("row");

        let read = crate::api::handle_request("GET", "/sessions/ordinary", &fixture.home(), None)?;

        assert_eq!(read.body, serde_json::to_string(&record)?);
        Ok(())
    }

    #[test]
    fn tcp_is_refused_before_the_request_is_parsed_or_the_store_is_opened() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;

        let (response, launches) =
            fixture.send_as(&fixture.request("req-1", &root), RequestAuthority::Tcp)?;
        assert_eq!(response.status, 403, "{}", response.body);
        assert_eq!(error_code(&response), "forbidden");
        assert!(launches.is_empty());
        assert!(!crate::api::store_path(&fixture.home()).exists());

        // The transport's own check needs no body at all.
        assert_eq!(
            preflight(RequestAuthority::Tcp, 0)?.map(|response| response.status),
            Some(403)
        );
        assert!(preflight(RequestAuthority::OwnerLocalIpc, 0)?.is_none());
        assert_eq!(
            preflight(RequestAuthority::OwnerLocalIpc, MAX_BODY_BYTES + 1)?
                .map(|response| response.status),
            Some(400)
        );
        assert!(is_route("POST", "/api/v1/dispatched-sessions"));
        assert!(!is_route("GET", "/api/v1/dispatched-sessions"));
        assert!(!is_route("POST", "/api/v1/sessions"));
        Ok(())
    }

    #[test]
    fn the_request_schema_is_closed() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let valid = fixture.request("req-1", &root);
        let mut unknown = valid.clone();
        unknown["launchPolicy"] = json!({ "approval": "never" });
        let mut missing = valid.clone();
        missing
            .as_object_mut()
            .expect("object")
            .remove("permission");
        let duplicate = valid
            .to_string()
            .replacen('{', r#"{"permission":"full","#, 1);
        let positional = json!(["req-1", "nova", "cody", root, "full", "codex", "stream", "p"]);
        let mut bad_id = valid.clone();
        bad_id["requestId"] = json!("Req 1");
        let mut relative = valid.clone();
        relative["projectRoot"] = json!("repo");
        let mut bad_mode = valid.clone();
        bad_mode["launchMode"] = json!("background");
        let mut padded = valid.clone();
        padded["familiarId"] = json!(" cody");

        for body in [
            unknown.to_string(),
            missing.to_string(),
            duplicate,
            positional.to_string(),
            bad_id.to_string(),
            relative.to_string(),
            bad_mode.to_string(),
            padded.to_string(),
            format!("{valid} {valid}"),
            "not json".to_owned(),
        ] {
            let mut launched = 0;
            let response = launch(
                &fixture.home(),
                Some(&body),
                RequestAuthority::OwnerLocalIpc,
                &mut |_, _| {
                    launched += 1;
                    Ok(())
                },
            )?;
            assert_eq!(response.status, 400, "{body}: {}", response.body);
            assert_eq!(error_code(&response), "invalid_request", "{body}");
            assert_eq!(launched, 0, "{body}");
        }
        assert!(!crate::api::store_path(&fixture.home()).exists());
        Ok(())
    }

    #[test]
    fn an_unenforceable_permission_is_refused_before_anything_is_reserved() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let mut request = fixture.request("req-1", &root);
        request["permission"] = json!("write");

        let (response, launches) = fixture.send(&request)?;

        assert_eq!(response.status, 400, "{}", response.body);
        assert_eq!(error_code(&response), "dispatch_permission_unsupported");
        assert_eq!(
            body(&response)["error"]["details"],
            json!({ "harness": "codex", "permission": "write" })
        );
        assert!(launches.is_empty());
        assert!(!crate::api::store_path(&fixture.home()).exists());

        // Each bundled adapter can enforce both modes; one that declares no
        // sandbox mapping can enforce neither.
        for mut spec in crate::harness::built_in_harness_specs() {
            for permission in [Permission::Full, Permission::ReadOnly] {
                assert!(!spec.sandbox_args(permission).is_empty(), "{}", spec.id);
            }
            spec.sandbox = None;
            assert!(spec.sandbox_args(Permission::ReadOnly).is_empty());
        }
        Ok(())
    }

    #[test]
    fn both_familiars_must_exist_and_differ() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        for (field, value, code) in [
            ("callerFamiliarId", "ghost", "unknown_familiar"),
            ("familiarId", "ghost", "unknown_familiar"),
            ("familiarId", "nova", "invalid_request"),
        ] {
            let mut request = fixture.request("req-1", &root);
            request[field] = json!(value);
            let (response, launches) = fixture.send(&request)?;
            assert_eq!(response.status, 400, "{field}: {}", response.body);
            assert_eq!(error_code(&response), code, "{field}");
            assert!(launches.is_empty());
        }
        assert_eq!(fixture.session_count().unwrap_or(0), 0);
        Ok(())
    }

    #[test]
    fn the_same_root_a_containing_root_and_a_contained_root_conflict() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let inner = fixture.root("repo/packages/app")?;
        let sibling = fixture.root("repo-two")?;
        let (first, _) = fixture.send(&fixture.request("req-1", &inner))?;
        assert_eq!(first.status, 201, "{}", first.body);
        let holder = session_id(&first);

        for (request_id, contested) in [("req-2", &inner), ("req-3", &root)] {
            let (response, launches) = fixture.send(&fixture.request(request_id, contested))?;
            assert_eq!(response.status, 409, "{}", response.body);
            assert_eq!(error_code(&response), "project_root_reserved");
            assert_eq!(
                body(&response)["error"]["details"],
                json!({ "sessionId": holder, "requestId": "req-1" })
            );
            assert!(launches.is_empty());
        }
        assert_eq!(fixture.session_count()?, 1);

        // A sibling directory is free, and once it is held a root inside it
        // is not.
        let (free, _) = fixture.send(&fixture.request("req-4", &sibling))?;
        assert_eq!(free.status, 201, "{}", free.body);
        let nested = fixture.root("repo-two/docs")?;
        let (response, _) = fixture.send(&fixture.request("req-5", &nested))?;
        assert_eq!(error_code(&response), "project_root_reserved");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_second_spelling_of_a_held_directory_conflicts() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let alias = fixture.temp.path().join("alias");
        std::os::unix::fs::symlink(&root, &alias)?;

        // A request that names the alias reserves the directory it resolves
        // to.
        let (first, launches) = fixture.send(&fixture.request("req-1", &alias))?;
        assert_eq!(first.status, 201, "{}", first.body);
        assert_eq!(
            Path::new(&launches[0].project_root),
            crate::project::canonical_project_root(&root)?
        );
        let (response, _) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(error_code(&response), "project_root_reserved");

        // A session recorded under a spelling the daemon did not canonicalize
        // still holds the directory it names, and the ones above and below.
        let other = fixture.root("other")?;
        let other_alias = fixture.temp.path().join("other-alias");
        std::os::unix::fs::symlink(&other, &other_alias)?;
        fixture.insert_ordinary_session("external", &other_alias.to_string_lossy(), "running")?;
        let inside = fixture.root("other/src")?;
        for (request_id, contested) in [("req-3", &other), ("req-4", &inside)] {
            let (response, _) = fixture.send(&fixture.request(request_id, contested))?;
            assert_eq!(
                error_code(&response),
                "project_root_reserved",
                "{request_id}"
            );
            assert_eq!(
                body(&response)["error"]["details"],
                json!({ "sessionId": "external" })
            );
        }
        Ok(())
    }

    #[test]
    fn an_active_ordinary_session_holds_its_root_and_an_orphaned_one_does_not() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let canonical = crate::project::canonical_project_root(&root)?;
        fixture.insert_ordinary_session("ordinary", &canonical.to_string_lossy(), "created")?;

        for status in ["created", "running"] {
            fixture.set_status("ordinary", status)?;
            let (response, launches) = fixture.send(&fixture.request("req-1", &root))?;
            assert_eq!(error_code(&response), "project_root_reserved", "{status}");
            assert_eq!(
                body(&response)["error"]["details"],
                json!({ "sessionId": "ordinary" })
            );
            assert!(launches.is_empty());
        }

        fixture.set_status("ordinary", "orphaned")?;
        let (response, _) = fixture.send(&fixture.request("req-1", &root))?;
        assert_eq!(response.status, 201, "{}", response.body);
        Ok(())
    }

    #[test]
    fn a_root_is_released_when_its_dispatched_session_ends() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        for (index, status) in ["completed", "failed", "killed", "cancelled", "idle"]
            .into_iter()
            .enumerate()
        {
            let (held, _) = fixture.send(&fixture.request(&format!("hold-{index}"), &root))?;
            assert_eq!(held.status, 201, "{status}: {}", held.body);
            let (refused, _) = fixture.send(&fixture.request(&format!("wait-{index}"), &root))?;
            assert_eq!(error_code(&refused), "project_root_reserved", "{status}");

            fixture.set_status(&session_id(&held), status)?;
        }
        let (free, _) = fixture.send(&fixture.request("after", &root))?;
        assert_eq!(free.status, 201, "{}", free.body);
        Ok(())
    }

    #[test]
    fn an_orphaned_dispatched_session_keeps_its_root_until_it_settles() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);

        fixture.set_status(&holder, "orphaned")?;
        let (refused, launches) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(error_code(&refused), "project_root_reserved");
        assert_eq!(
            body(&refused)["error"]["details"],
            json!({ "sessionId": holder, "requestId": "req-1" })
        );
        assert!(launches.is_empty());

        fixture.set_status(&holder, "completed")?;
        let (free, _) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(free.status, 201, "{}", free.body);
        Ok(())
    }

    #[test]
    fn a_failed_start_releases_the_root() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let response = launch(
            &fixture.home(),
            Some(&fixture.request("req-1", &root).to_string()),
            RequestAuthority::OwnerLocalIpc,
            &mut |_, _| anyhow::bail!("harness executable is missing"),
        )?;

        assert_eq!(response.status, 500, "{}", response.body);
        assert_eq!(error_code(&response), "launch_failed");
        let failed = body(&response)["error"]["details"]["sessionId"]
            .as_str()
            .expect("failed session id")
            .to_owned();
        let record = store::get_session(&fixture.conn()?, &failed)?.expect("row");
        assert_eq!(record.status, "failed");

        let (retry, launches) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(retry.status, 201, "{}", retry.body);
        assert_eq!(launches.len(), 1);
        Ok(())
    }

    #[test]
    fn a_repeated_request_returns_the_original_session_and_never_launches_twice() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let request = fixture.request("req-1", &root);
        let (first, launches) = fixture.send(&request)?;
        assert_eq!(first.status, 201, "{}", first.body);
        assert_eq!(launches.len(), 1);

        // Member order and spelling of the root do not make it a different
        // request.
        let mut reordered = serde_json::Map::new();
        for (key, value) in request.as_object().expect("object").iter().rev() {
            reordered.insert(key.clone(), value.clone());
        }
        for again in [request.clone(), Value::Object(reordered)] {
            let (replay, launches) = fixture.send(&again)?;
            assert_eq!(replay.status, 200, "{}", replay.body);
            assert!(launches.is_empty());
            assert_eq!(session_id(&replay), session_id(&first));
            assert_eq!(body(&replay)["dispatch"], body(&first)["dispatch"]);
        }
        // The replay reports the session as it is now.
        fixture.set_status(&session_id(&first), "completed")?;
        let (replay, _) = fixture.send(&request)?;
        assert_eq!(body(&replay)["status"], "completed");

        let mut different = request.clone();
        different["prompt"] = json!("Rewrite the change.");
        let (conflict, launches) = fixture.send(&different)?;
        assert_eq!(conflict.status, 409, "{}", conflict.body);
        assert_eq!(error_code(&conflict), "dispatch_request_conflict");
        assert_eq!(
            body(&conflict)["error"]["details"],
            json!({ "requestId": "req-1" })
        );
        assert!(launches.is_empty());

        fixture.conn()?.execute(
            "DELETE FROM sessions WHERE id = ?1",
            params![session_id(&first)],
        )?;
        let (gone, launches) = fixture.send(&request)?;
        assert_eq!(error_code(&gone), "dispatch_request_conflict");
        assert!(launches.is_empty());
        assert_eq!(fixture.session_count()?, 0);
        Ok(())
    }

    #[test]
    fn concurrent_dispatches_into_one_root_admit_exactly_one() -> Result<()> {
        const DISPATCHES: usize = 8;
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        // Initialize the store once so every thread races on admission, not
        // on schema creation.
        drop(fixture.conn()?);
        let barrier = std::sync::Barrier::new(DISPATCHES);
        let launched = AtomicUsize::new(0);
        let home = fixture.home();

        let statuses = std::thread::scope(|scope| {
            let handles = (0..DISPATCHES)
                .map(|index| {
                    let body = fixture.request(&format!("req-{index}"), &root).to_string();
                    let (barrier, launched, home) = (&barrier, &launched, &home);
                    scope.spawn(move || {
                        barrier.wait();
                        launch(
                            home,
                            Some(&body),
                            RequestAuthority::OwnerLocalIpc,
                            &mut |_, _| {
                                launched.fetch_add(1, Ordering::SeqCst);
                                Ok(())
                            },
                        )
                        .map(|response| (response.status, error_code(&response)))
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("dispatch thread"))
                .collect::<Result<Vec<_>>>()
        })?;

        let admitted = statuses.iter().filter(|(status, _)| *status == 201).count();
        assert_eq!(admitted, 1, "{statuses:?}");
        for (status, code) in &statuses {
            if *status != 201 {
                assert_eq!((*status, code.as_str()), (409, "project_root_reserved"));
            }
        }
        assert_eq!(launched.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.session_count()?, 1);
        Ok(())
    }

    #[test]
    fn ordinary_launches_into_a_root_a_dispatch_holds_are_refused() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("workspace/repo")?;
        let nested = fixture.root("workspace/repo/packages/app")?;
        let containing = fixture.root("workspace")?;
        let sibling = fixture.root("workspace/other")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);

        for (index, reserved) in [&root, &nested, &containing].into_iter().enumerate() {
            let before = fixture.session_count()?;
            fixture.assert_reserved(&fixture.post_session(reserved)?, &holder, "req-1");
            fixture.assert_reserved(
                &fixture.register_external(&format!("external-{index}"), reserved)?,
                &holder,
                "req-1",
            );
            assert_eq!(fixture.session_count()?, before, "nothing was recorded");
        }

        // A sibling of the held root is not the dispatch's business.
        let launched = fixture.post_session(&sibling)?;
        assert_eq!(launched.status, 201, "{}", launched.body);
        let registered = fixture.register_external("external-sibling", &sibling)?;
        assert_eq!(registered.status, 201, "{}", registered.body);
        Ok(())
    }

    #[test]
    fn every_session_insert_is_checked_whichever_path_makes_it() -> Result<()> {
        // `coven run`, patch sessions and automation runs insert their row
        // through the store directly rather than through an API route.
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let root_text = root.to_string_lossy().into_owned();
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);

        for status in ["created", "running"] {
            let error = fixture
                .insert_ordinary_session(&format!("direct-{status}"), &root_text, status)
                .expect_err("an active session in a held root is refused");
            let reserved = error
                .downcast_ref::<RootReserved>()
                .expect("the refusal is typed");
            assert_eq!(reserved.session_id, holder);
            assert_eq!(reserved.request_id, "req-1");
            assert!(error.to_string().contains(&holder), "{error}");
        }
        // Rows that are not a running harness session are records, not
        // launches, and are stored as before.
        for status in ["completed", "idle", "active"] {
            fixture.insert_ordinary_session(&format!("record-{status}"), &root_text, status)?;
        }
        // The idempotent insert leaves an existing row alone, so it has
        // nothing to refuse even when that row names the held root.
        let conn = fixture.conn()?;
        let mut existing = store::get_session(&conn, "record-completed")?.expect("stored row");
        existing.status = "running".to_owned();
        assert!(!store::insert_session_if_absent(&conn, &existing)?);
        assert_eq!(
            store::get_session(&conn, "record-completed")?
                .expect("stored row")
                .status,
            "completed"
        );
        Ok(())
    }

    #[test]
    fn ordinary_launches_are_admitted_again_once_the_dispatch_ends() -> Result<()> {
        for terminal in ["completed", "failed", "cancelled", "killed", "idle"] {
            let fixture = Fixture::new()?;
            let root = fixture.root("repo")?;
            let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
            let holder = session_id(&held);
            fixture.assert_reserved(&fixture.post_session(&root)?, &holder, "req-1");

            fixture.set_status(&holder, terminal)?;
            let launched = fixture.post_session(&root)?;
            assert_eq!(launched.status, 201, "{terminal}: {}", launched.body);
        }

        // A dispatched session the daemon lost at a restart still holds.
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);
        fixture.set_status(&holder, "orphaned")?;
        fixture.assert_reserved(&fixture.post_session(&root)?, &holder, "req-1");
        Ok(())
    }

    #[test]
    fn with_nothing_reserved_ordinary_launches_are_unchanged() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        // Ordinary sessions never held a root against each other.
        for _ in 0..2 {
            let launched = fixture.post_session(&root)?;
            assert_eq!(launched.status, 201, "{}", launched.body);
            assert!(body(&launched).get("dispatch").is_none());
        }
        let registered = fixture.register_external("external-1", &root)?;
        assert_eq!(registered.status, 201, "{}", registered.body);
        let repeated = fixture.register_external("external-1", &root)?;
        assert_eq!(repeated.status, 200, "{}", repeated.body);
        // A root that no longer exists is still only a string to the store.
        fixture.insert_ordinary_session("gone", "/no/such/root", "running")?;
        let reservations: i64 =
            fixture
                .conn()?
                .query_row("SELECT COUNT(*) FROM dispatch_reservations", [], |row| {
                    row.get(0)
                })?;
        assert_eq!(reservations, 0);
        Ok(())
    }

    #[test]
    fn a_dispatch_and_ordinary_launches_racing_into_one_root_never_both_win() -> Result<()> {
        for round in 0..6 {
            let fixture = std::sync::Arc::new(Fixture::new()?);
            let root = fixture.root("repo")?;
            // Open the store once so its first-use setup is not part of the race.
            drop(fixture.conn()?);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
            let dispatch = {
                let (fixture, root, barrier) = (fixture.clone(), root.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    fixture
                        .send(&fixture.request("req-race", &root))
                        .map(|(response, _)| response.status)
                })
            };
            let ordinary: Vec<_> = (0..5)
                .map(|_| {
                    let (fixture, root, barrier) = (fixture.clone(), root.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        fixture.post_session(&root).map(|response| response.status)
                    })
                })
                .collect();
            let dispatched = dispatch.join().expect("dispatch thread")?;
            let mut admitted = 0;
            for handle in ordinary {
                match handle.join().expect("launch thread")? {
                    201 => admitted += 1,
                    409 => {}
                    other => panic!("round {round}: unexpected status {other}"),
                }
            }
            assert!(
                matches!(dispatched, 201 | 409),
                "round {round}: unexpected dispatch status {dispatched}"
            );
            // Whichever committed first decides: a dispatch excludes every
            // ordinary launch, and one ordinary launch excludes the dispatch.
            assert_ne!(
                dispatched == 201,
                admitted > 0,
                "round {round}: dispatch {dispatched}, ordinary launches admitted {admitted}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_daemon_restart_keeps_a_dispatched_sessions_root_and_attribution() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let other = fixture.root("other")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);
        assert_eq!(fixture.post_session(&other)?.status, 201);

        // What the daemon does on startup with the sessions its predecessor
        // was hosting: both become `orphaned`.
        let recovered =
            crate::daemon::recover_orphaned_sessions(&fixture.home(), "2026-12-15T12:00:00Z")?;
        assert_eq!(recovered, 2);

        // The dispatched session still holds its root, against a dispatch
        // and against an ordinary launch, and still says who asked for it.
        let (refused, launches) = fixture.send(&fixture.request("req-2", &root))?;
        fixture.assert_reserved(&refused, &holder, "req-1");
        assert!(launches.is_empty());
        fixture.assert_reserved(&fixture.post_session(&root)?, &holder, "req-1");
        let read = crate::api::handle_request(
            "GET",
            &format!("/api/v1/sessions/{holder}"),
            &fixture.home(),
            None,
        )?;
        let record = body(&read);
        assert_eq!(record["status"], "orphaned");
        assert_eq!(record["dispatch"]["requestId"], "req-1");
        assert_eq!(record["dispatch"]["callerFamiliarId"], "nova");
        assert_eq!(record["dispatch"]["permission"], "read-only");
        assert!(record["dispatch"].get("releasedAt").is_none());

        // Asking again for the same dispatch reports it; nothing relaunches.
        let (replayed, launches) = fixture.send(&fixture.request("req-1", &root))?;
        assert_eq!(replayed.status, 200, "{}", replayed.body);
        assert_eq!(body(&replayed)["status"], "orphaned");
        assert!(launches.is_empty());

        // The ordinary session the restart orphaned holds nothing.
        let (admitted, _) = fixture.send(&fixture.request("req-3", &other))?;
        assert_eq!(admitted.status, 201, "{}", admitted.body);
        Ok(())
    }

    #[test]
    fn a_liveness_sweep_leaves_a_dispatched_sessions_root_held() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);

        // The write the daemon's sweep makes for a session whose process it
        // can no longer find.
        assert!(store::mark_session_orphaned_if_running(
            &fixture.conn()?,
            &holder,
            "2026-12-15T12:00:00Z"
        )?);

        let (refused, _) = fixture.send(&fixture.request("req-2", &root))?;
        fixture.assert_reserved(&refused, &holder, "req-1");
        fixture.assert_reserved(&fixture.post_session(&root)?, &holder, "req-1");
        Ok(())
    }

    #[test]
    fn the_owner_releases_an_orphaned_hold_and_the_release_is_recorded() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);
        fixture.set_status(&holder, "orphaned")?;

        // The command takes a unique prefix, like the other session commands.
        crate::release_dispatch_command(&fixture.home(), &holder[..8])?;

        let read = crate::api::handle_request(
            "GET",
            &format!("/api/v1/sessions/{holder}"),
            &fixture.home(),
            None,
        )?;
        let record = body(&read);
        assert_eq!(record["status"], "orphaned");
        assert_eq!(record["dispatch"]["requestId"], "req-1");
        assert!(record["dispatch"]["releasedAt"].is_string(), "{record}");

        // Releasing again changes nothing.
        let conn = fixture.conn()?;
        let recorded = record["dispatch"]["releasedAt"].clone();
        assert_eq!(
            release(&conn, &holder, "2030-01-01T00:00:00Z")?,
            Release::AlreadyReleased
        );
        assert_eq!(
            attribution(&conn, &holder)?
                .expect("attribution")
                .released_at
                .map(Value::from),
            Some(recorded)
        );

        // The root is free for an ordinary launch and then, once that ends,
        // for a new dispatch.
        let launched = fixture.post_session(&root)?;
        assert_eq!(launched.status, 201, "{}", launched.body);
        fixture.set_status(&session_id(&launched), "completed")?;
        let (admitted, _) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(admitted.status, 201, "{}", admitted.body);
        Ok(())
    }

    #[test]
    fn release_is_only_for_a_dispatched_session_the_daemon_lost() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);
        let conn = fixture.conn()?;
        let now = "2026-12-15T12:00:00Z";

        // A live session is killed, not released: its hold stays.
        for status in ["running", "created"] {
            fixture.set_status(&holder, status)?;
            let error = release(&conn, &holder, now).expect_err("a live hold is not released");
            assert!(error.to_string().contains("coven kill"), "{error}");
            assert!(crate::release_dispatch_command(&fixture.home(), &holder).is_err());
            let (refused, _) = fixture.send(&fixture.request("req-2", &root))?;
            fixture.assert_reserved(&refused, &holder, "req-1");
        }

        // A session that settled had already freed its root.
        fixture.set_status(&holder, "completed")?;
        assert_eq!(release(&conn, &holder, now)?, Release::NotHolding);
        assert!(attribution(&conn, &holder)?
            .expect("attribution")
            .released_at
            .is_none());

        // A session that was not dispatched has nothing to release.
        fixture.insert_ordinary_session("ordinary", "/no/such/root", "orphaned")?;
        let error = release(&conn, "ordinary", now).expect_err("not a dispatched session");
        assert!(error.to_string().contains("was not dispatched"), "{error}");
        assert!(release(&conn, "no-such-session", now).is_err());
        assert!(crate::release_dispatch_command(&fixture.home(), "no-such-session").is_err());
        Ok(())
    }

    #[test]
    fn the_release_command_is_parsed_and_stays_out_of_public_help() {
        use clap::{CommandFactory, Parser};

        let cli = crate::Cli::parse_from(["coven", "dispatch", "release", "abc123"]);
        assert!(matches!(
            cli.command,
            Some(crate::Command::Dispatch {
                command: crate::DispatchCommand::Release { ref session_id },
            }) if session_id == "abc123"
        ));
        let root = crate::Cli::command();
        let dispatch = root
            .get_subcommands()
            .find(|command| command.get_name() == "dispatch")
            .expect("dispatch command");
        assert!(dispatch.is_hide_set());
    }
}
