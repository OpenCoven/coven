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
    root_identity TEXT,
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

fn permission_unsupported(
    harness: &str,
    permission: &str,
    launch_mode: &str,
) -> Result<ApiResponse> {
    api_error(
        400,
        "dispatch_permission_unsupported",
        "The harness cannot enforce the requested permission in this launch mode. Nothing was reserved or started.",
        Some(json!({ "harness": harness, "permission": permission, "launchMode": launch_mode })),
    )
}

/// Joins a reservation to the session it was written with. A session row
/// carries its dispatch's timestamp, so a later row that reuses the id of a
/// deleted dispatched session (ids are caller-chosen on external
/// registration) inherits neither the hold nor the attribution.
const OWN_SESSION_JOIN: &str =
    "JOIN sessions s ON s.id = r.session_id AND s.created_at = r.reserved_at";

/// The dispatch attribution of `session_id`, if a dispatch launched it.
pub(crate) fn attribution(conn: &Connection, session_id: &str) -> Result<Option<Attribution>> {
    conn.query_row(
        &format!(
            "SELECT r.request_id, r.caller_familiar_id, r.permission, r.reserved_at, r.released_at
             FROM dispatch_reservations r {OWN_SESSION_JOIN}
             WHERE r.session_id = ?1"
        ),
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

impl DirId {
    /// The form stored with a reservation, so a held directory is still
    /// recognized after it is renamed or moved.
    fn encode(self) -> String {
        format!("{:x}:{:x}", self.volume, self.file)
    }

    fn decode(stored: &str) -> Option<Self> {
        let (volume, file) = stored.split_once(':')?;
        Some(Self {
            volume: u64::from_str_radix(volume, 16).ok()?,
            file: u128::from_str_radix(file, 16).ok()?,
        })
    }
}

#[cfg(unix)]
fn dir_id(path: &Path) -> Option<DirId> {
    use std::os::unix::fs::MetadataExt;

    let metadata = std::fs::metadata(path).ok()?;
    // Inode 0 is what a filesystem without stable inodes reports; it
    // identifies nothing.
    (metadata.is_dir() && metadata.ino() != 0).then(|| DirId {
        volume: metadata.dev(),
        file: u128::from(metadata.ino()),
    })
}

#[cfg(windows)]
fn dir_id(path: &Path) -> Option<DirId> {
    handle_id(&open_dir(path)?)
}

/// Opens a directory for its identity only.
#[cfg(windows)]
fn open_dir(path: &Path) -> Option<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    if !path.is_dir() {
        return None;
    }
    // Backup semantics are what let a directory be opened at all; no access
    // right is requested because only its identity is read.
    std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .ok()
}

#[cfg(windows)]
fn handle_id(file: &std::fs::File) -> Option<DirId> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };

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

/// Where the directory `id`, reserved at `recorded`, is now, asked of the
/// filesystem by identity. Nothing is listed, so the cost does not depend on
/// any directory's size.
///
/// `None` means it was not found: it no longer exists, its volume cannot look
/// up a directory by identity (exFAT, for one), or a directory above it denies
/// this user the search. The result may be stale, so the caller compares it
/// with `id` again. That shows the directory has this identity now, not that
/// it is the one reserved: an identity that was given to another directory
/// since passes too.
///
/// macOS identifies a volume by its device number, and gives the number of a
/// detached volume to the next one attached. The number is trusted only while
/// what is left of `recorded` is on a volume that has it. The cost is a miss
/// when a volume is mounted at another path under the same number, which is
/// preferred to refusing launches on an unrelated volume.
#[cfg(target_os = "macos")]
fn locate_dir(id: DirId, recorded: &Path, _requested: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;

    extern "C" {
        /// `fsgetpath(2)`, macOS 10.13 and later. Not in the `libc` crate.
        fn fsgetpath(
            buffer: *mut libc::c_char,
            size: libc::size_t,
            volume: *const [i32; 2],
            object: u64,
        ) -> libc::ssize_t;
    }

    if recorded.ancestors().find_map(dir_id)?.volume != id.volume {
        return None;
    }
    // The system finds the volume by the first word, its device number.
    let volume = [i32::try_from(id.volume).ok()?, 0];
    let object = u64::try_from(id.file).ok()?;
    let mut buffer = vec![0u8; usize::try_from(libc::PATH_MAX).ok()?];
    // SAFETY: `buffer` is writable for the length passed, and `volume` has
    // the size and alignment of an `fsid_t` and outlives the call.
    let written = unsafe { fsgetpath(buffer.as_mut_ptr().cast(), buffer.len(), &volume, object) };
    // The count includes the terminating NUL.
    buffer.truncate(usize::try_from(written).ok()?.checked_sub(1)?);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
}

/// As above. Windows opens by identity relative to a handle on the same
/// volume, which either path or a directory above it supplies. The volume is
/// identified by its serial number, which stays with it, so the requested path
/// serves as well as the recorded one, whose drive letter may have changed.
#[cfg(windows)]
fn locate_dir(id: DirId, recorded: &Path, requested: &Path) -> Option<PathBuf> {
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle},
    };
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            ExtendedFileIdType, FileIdType, GetFinalPathNameByHandleW, OpenFileById,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_128, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        },
    };

    let on_volume = [recorded, requested]
        .into_iter()
        .flat_map(Path::ancestors)
        .filter_map(open_dir)
        .find(|file| handle_id(file).is_some_and(|found| found.volume == id.volume))?;
    // NTFS identities fit the 64-bit form; ReFS needs the 128-bit one.
    let short = u64::try_from(id.file).ok().map(|file| {
        (
            FileIdType,
            FILE_ID_DESCRIPTOR_0 {
                FileId: file.cast_signed(),
            },
        )
    });
    let extended = (
        ExtendedFileIdType,
        FILE_ID_DESCRIPTOR_0 {
            ExtendedFileId: FILE_ID_128 {
                Identifier: id.file.to_le_bytes(),
            },
        },
    );
    let file = short
        .into_iter()
        .chain([extended])
        .find_map(|(kind, value)| {
            let descriptor = FILE_ID_DESCRIPTOR {
                dwSize: u32::try_from(std::mem::size_of::<FILE_ID_DESCRIPTOR>())
                    .expect("FILE_ID_DESCRIPTOR size fits in u32"),
                Type: kind,
                Anonymous: value,
            };
            // SAFETY: `on_volume` owns a valid handle, `descriptor` is fully
            // initialized for its type and outlives the call, and null security
            // attributes are allowed.
            let handle = unsafe {
                OpenFileById(
                    on_volume.as_raw_handle() as _,
                    &descriptor,
                    0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    FILE_FLAG_BACKUP_SEMANTICS,
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return None;
            }
            // SAFETY: the call above returned this handle and nothing else owns
            // it.
            let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
            (handle_id(&file) == Some(id)).then_some(file)
        })?;
    // The longest path Windows supports, so one call is enough.
    let mut buffer = vec![0u16; 32_768];
    // SAFETY: `file` owns a valid handle and `buffer` is writable for the
    // length passed.
    let written = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle() as _,
            buffer.as_mut_ptr(),
            u32::try_from(buffer.len()).ok()?,
            0,
        )
    };
    let written = usize::try_from(written).ok()?;
    // Zero is a failure; a length that does not fit is one too.
    (written != 0 && written < buffer.len())
        .then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..written])))
}

/// Linux opens a file by identity only for a privileged process, so there a
/// held directory that left its recorded path is recognized from itself and
/// from inside it, but not from above.
#[cfg(not(any(target_os = "macos", windows)))]
fn locate_dir(_id: DirId, _recorded: &Path, _requested: &Path) -> Option<PathBuf> {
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
        // A launch path stores a canonical root, but an externally
        // registered session stores the path as it was given, which may be
        // a link into another directory.
        let resolved = crate::project::canonical_project_root(other).ok();
        let other = resolved.as_deref().unwrap_or(other);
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

    /// Whether this root conflicts with a held one. The identity recorded at
    /// reservation time still finds the held directory after it has been
    /// renamed or moved: from the directory itself and anything inside it by
    /// comparing identities, and from a directory it was moved into by asking
    /// the filesystem where it is now.
    fn conflicts_with_hold(&self, held_root: &Path, held_identity: Option<&str>) -> bool {
        if self.conflicts_with(held_root) {
            return true;
        }
        let Some(held) = held_identity.and_then(DirId::decode) else {
            return false;
        };
        if self.chain.contains(&held) {
            return true;
        }
        let Some(id) = self.id else {
            return false;
        };
        // While the held directory is still at its recorded path, the
        // comparison above has already covered every directory over it.
        if dir_id(held_root) == Some(held) {
            return false;
        }
        locate_dir(held, held_root, &self.canonical).is_some_and(|path| {
            let chain = identity_chain(&path);
            chain.first() == Some(&held) && chain.contains(&id)
        })
    }
}

/// The session holding a root that conflicts with a new dispatch.
struct Holder {
    session_id: String,
    request_id: Option<String>,
}

/// A root a dispatched session holds now.
struct Hold {
    session_id: String,
    request_id: String,
    project_root: String,
    identity: Option<String>,
}

/// Every hold in force, oldest first, leaving out `except`'s own.
fn active_holds(conn: &Connection, except: Option<&str>) -> Result<Vec<Hold>> {
    let mut holds = conn.prepare(&format!(
        "SELECT r.session_id, r.request_id, r.project_root, r.root_identity
         FROM dispatch_reservations r {OWN_SESSION_JOIN}
         WHERE r.released_at IS NULL AND s.status IN ({ACTIVE_DISPATCH_STATUSES})
           AND (?1 IS NULL OR r.session_id <> ?1)
         ORDER BY r.reserved_at, r.session_id"
    ))?;
    let holds = holds
        .query_map(params![except], |row| {
            Ok(Hold {
                session_id: row.get(0)?,
                request_id: row.get(1)?,
                project_root: row.get(2)?,
                identity: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()
        .context("failed to read dispatch reservations")?;
    Ok(holds)
}

fn conflicting_holder(conn: &Connection, root: &RootKey) -> Result<Option<Holder>> {
    for hold in active_holds(conn, None)? {
        if root.conflicts_with_hold(Path::new(&hold.project_root), hold.identity.as_deref()) {
            return Ok(Some(Holder {
                session_id: hold.session_id,
                request_id: Some(hold.request_id),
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
    let holds = active_holds(conn, Some(&record.id))?;
    if holds.is_empty() {
        return Ok(());
    }
    // Launch paths store a canonical root already; canonicalizing again
    // covers the ones that store the path as it was given.
    let given = Path::new(&record.project_root);
    let root = RootKey::new(
        crate::project::canonical_project_root(given).unwrap_or_else(|_| given.to_path_buf()),
    );
    for hold in holds {
        if root.conflicts_with_hold(Path::new(&hold.project_root), hold.identity.as_deref()) {
            return Err(RootReserved {
                session_id: hold.session_id,
                request_id: hold.request_id,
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
    // An unknown mode, and read-only for an interactive launch, are decided
    // by the request alone, so they are refused before the store is opened.
    let unsupported =
        || permission_unsupported(&request.harness, &request.permission, &request.launch_mode);
    let Some(permission) = parse_permission(&request.permission) else {
        return unsupported();
    };
    // An interactive session's own input can leave the harness's read-only
    // mode (approve a plan, switch modes, grant an escalation), so the
    // daemon cannot hold it there.
    if permission == Permission::ReadOnly && launch_mode == HarnessLaunchMode::Interactive {
        return unsupported();
    }
    // The digest covers the request's members as sent, in a fixed order,
    // so a retry is recognized whatever has happened to its root, familiars
    // or harness since.
    let digest = sha256_hex(
        serde_json::to_string(&(
            &request.request_id,
            &request.caller_familiar_id,
            &request.familiar_id,
            &request.project_root,
            &request.permission,
            &request.harness,
            &request.launch_mode,
            &request.model,
            &request.prompt,
            &request.title,
        ))
        .context("failed to serialize dispatch request digest")?
        .as_bytes(),
    );
    let mut conn = store::open_store(&crate::api::store_path(coven_home))?;
    // Answer a repeated request before anything about the present is
    // checked, and before the maintenance gate: a caller asking whether its
    // launch happened is owed that answer after the worktree is gone and
    // during maintenance too.
    if let Some(response) = replay_response(&conn, &request.request_id, &digest)? {
        return Ok(response);
    }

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
        return unsupported();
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

    let launch = SessionLaunch {
        stream_text: false,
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
                permission, project_root, root_identity, reserved_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                record.id,
                dispatch.request_id,
                digest,
                dispatch.caller_familiar_id,
                familiar,
                dispatch.permission,
                record.project_root,
                root.id.map(DirId::encode),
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
             JOIN sessions s ON s.id = r.session_id AND s.created_at = r.reserved_at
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
            assert_eq!(changed, 1, "the session exists");
            Ok(())
        }

        fn record(&self, id: &str, root: &str, status: &str) -> store::SessionRecord {
            session_launch::new_session_record(session_launch::NewSessionParams {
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
            })
        }

        fn insert_ordinary_session(&self, id: &str, root: &str, status: &str) -> Result<()> {
            store::insert_session(&self.conn()?, &self.record(id, root, status))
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

        /// Every way of starting a session in `root` is refused for
        /// `holder`: a dispatch, the ordinary daemon launch, an external
        /// registration, and the store insert that `coven run`, patch
        /// sessions and automations share. Nothing is launched or recorded.
        #[cfg(any(target_os = "macos", windows))]
        fn assert_held_on_every_path(
            &self,
            root: &Path,
            holder: &str,
            request_id: &str,
        ) -> Result<()> {
            let sessions = self.session_count()?;
            let (refused, launches) = self.send(&self.request("contender", root))?;
            self.assert_reserved(&refused, holder, request_id);
            assert!(launches.is_empty());
            self.assert_reserved(&self.post_session(root)?, holder, request_id);
            self.assert_reserved(
                &self.register_external("contender", root)?,
                holder,
                request_id,
            );
            let error = self
                .insert_ordinary_session("contender", &root.to_string_lossy(), "running")
                .expect_err("the store refuses the row");
            let reserved = error.downcast_ref::<RootReserved>().expect("a hold");
            assert_eq!(reserved.session_id, holder);
            assert_eq!(self.session_count()?, sessions);
            Ok(())
        }

        /// Dispatches into `root`, then loses the daemon as an interrupted
        /// one is lost: its successor marks the session `orphaned`.
        #[cfg(any(target_os = "macos", windows))]
        fn hold_through_a_restart(&self, request_id: &str, root: &Path) -> Result<String> {
            let (held, _) = self.send(&self.request(request_id, root))?;
            assert_eq!(held.status, 201, "{}", held.body);
            crate::daemon::recover_orphaned_sessions(&self.home(), "2026-12-15T12:00:00Z")?;
            Ok(session_id(&held))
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

        // Coven Calls records who delegated to whom, for which session.
        let calls = crate::coven_calls::load_calls(&fixture.home())?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].caller_familiar_id, "nova");
        assert_eq!(calls[0].callee_familiar_id, "cody");
        assert_eq!(calls[0].session_id.as_deref(), Some(launch.id.as_str()));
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
            json!({ "harness": "codex", "permission": "write", "launchMode": "nonInteractive" })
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

        // Member order does not make it a different request.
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
    fn the_store_refuses_an_active_session_row_in_a_held_root() -> Result<()> {
        // `coven run`, patch sessions and automation runs insert their row
        // with this store function rather than through an API route. This
        // proves the function they share, not each of those entry points.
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

    #[test]
    fn read_only_is_refused_for_a_launch_whose_own_input_could_leave_it() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let mut request = fixture.request("req-1", &root);
        request["launchMode"] = json!("interactive");

        let (refused, launches) = fixture.send(&request)?;
        assert_eq!(refused.status, 400, "{}", refused.body);
        assert_eq!(error_code(&refused), "dispatch_permission_unsupported");
        assert_eq!(
            body(&refused)["error"]["details"],
            json!({ "harness": "codex", "permission": "read-only", "launchMode": "interactive" })
        );
        assert!(launches.is_empty());
        assert_eq!(fixture.session_count()?, 0);

        // Full access has nothing to escalate to, so it may be interactive.
        request["permission"] = json!("full");
        let (admitted, _) = fixture.send(&request)?;
        assert_eq!(admitted.status, 201, "{}", admitted.body);
        Ok(())
    }

    #[test]
    fn a_retry_is_answered_after_its_root_is_gone() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("worktree")?;
        let request = fixture.request("req-1", &root);
        let (first, _) = fixture.send(&request)?;
        fixture.set_status(&session_id(&first), "completed")?;
        std::fs::remove_dir_all(&root)?;

        let (replay, launches) = fixture.send(&request)?;
        assert_eq!(replay.status, 200, "{}", replay.body);
        assert_eq!(session_id(&replay), session_id(&first));
        assert!(launches.is_empty());

        // A new request for the missing root is still an invalid one.
        let (invalid, _) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(invalid.status, 400, "{}", invalid.body);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_into_or_above_a_held_root_conflicts_however_it_was_stored() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("workspace/repo")?;
        fixture.root("workspace/repo/packages/app")?;
        let links = fixture.root("links")?;
        let into = links.join("into");
        let above = links.join("above");
        std::os::unix::fs::symlink(root.join("packages/app"), &into)?;
        std::os::unix::fs::symlink(root.parent().expect("workspace"), &above)?;

        // An externally registered session stores its root as given. A
        // dispatch into the directory that link leads into, or out of, must
        // still see it.
        for (index, link) in [&into, &above].into_iter().enumerate() {
            let id = format!("external-{index}");
            let registered = fixture.register_external(&id, link)?;
            assert_eq!(registered.status, 201, "{}", registered.body);
            let stored = store::get_session(&fixture.conn()?, &id)?.expect("external session");
            assert_eq!(Path::new(&stored.project_root), link.as_path());

            let (refused, _) = fixture.send(&fixture.request(&format!("req-{index}"), &root))?;
            assert_eq!(refused.status, 409, "{}", refused.body);
            assert_eq!(
                body(&refused)["error"]["details"],
                json!({ "sessionId": id })
            );
            fixture.set_status(&id, "completed")?;
        }

        // And the other way round: with the root held, a launch named by
        // either link is refused.
        let (held, _) = fixture.send(&fixture.request("req-held", &root))?;
        let holder = session_id(&held);
        for (index, link) in [&into, &above].into_iter().enumerate() {
            fixture.assert_reserved(&fixture.post_session(link)?, &holder, "req-held");
            fixture.assert_reserved(
                &fixture.register_external(&format!("later-{index}"), link)?,
                &holder,
                "req-held",
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_held_root_is_still_held_after_it_is_renamed() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        fixture.root("repo/packages/app")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);

        let moved = fixture.temp.path().join("moved");
        std::fs::rename(&root, &moved)?;

        // The session's process is still working in that directory. Its old
        // path names nothing now, so only the recorded identity finds it.
        fixture.assert_reserved(&fixture.post_session(&moved)?, &holder, "req-1");
        fixture.assert_reserved(
            &fixture.post_session(&moved.join("packages/app"))?,
            &holder,
            "req-1",
        );
        let (refused, _) = fixture.send(&fixture.request("req-2", &moved))?;
        fixture.assert_reserved(&refused, &holder, "req-1");
        Ok(())
    }

    // The next tests need the system to find a directory by its identity
    // alone, which Linux does not offer an ordinary process (see
    // `locate_dir`).
    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_project_moved_to_another_parent_is_held_against_that_parent() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("here/repo")?;
        fixture.root("here/repo/packages/app")?;
        let above = fixture.root("there")?;
        let parent = fixture.root("there/inner")?;
        let sibling = fixture.root("there/inner/sibling")?;
        let request = fixture.request("req-1", &root);
        let holder = fixture.hold_through_a_restart("req-1", &root)?;

        let moved = parent.join("renamed");
        std::fs::rename(&root, &moved)?;

        for contested in [&moved, &moved.join("packages/app"), &parent, &above] {
            fixture.assert_held_on_every_path(contested, &holder, "req-1")?;
        }

        // The dispatch itself is still answered, not launched again.
        let (replay, launches) = fixture.send(&request)?;
        assert_eq!(replay.status, 200, "{}", replay.body);
        assert_eq!(session_id(&replay), holder);
        assert!(launches.is_empty());

        // The project's new siblings are as free as its old ones were.
        let (free, _) = fixture.send(&fixture.request("req-sibling", &sibling))?;
        assert_eq!(free.status, 201, "{}", free.body);
        fixture.set_status(&session_id(&free), "completed")?;

        // The owner's release frees the new parent too.
        crate::release_dispatch_command(&fixture.home(), &holder)?;
        let (admitted, _) = fixture.send(&fixture.request("req-2", &parent))?;
        assert_eq!(admitted.status, 201, "{}", admitted.body);
        Ok(())
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_moved_project_is_released_when_its_session_ends() -> Result<()> {
        let fixture = Fixture::new()?;
        let parent = fixture.root("there")?;
        for status in ["completed", "killed", "failed"] {
            let root = fixture.root(&format!("here/{status}"))?;
            let holder = fixture.hold_through_a_restart(&format!("hold-{status}"), &root)?;
            std::fs::rename(&root, parent.join(status))?;
            fixture.assert_held_on_every_path(&parent, &holder, &format!("hold-{status}"))?;

            fixture.set_status(&holder, status)?;
            let launched = fixture.post_session(&parent)?;
            assert_eq!(launched.status, 201, "{status}: {}", launched.body);
            fixture.set_status(&session_id(&launched), "completed")?;
        }
        Ok(())
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn a_moved_project_is_found_after_a_second_move_and_a_replacement() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("here/repo")?;
        let first = fixture.root("first")?;
        let second = fixture.root("second")?;
        let holder = fixture.hold_through_a_restart("req-1", &root)?;

        std::fs::rename(&root, first.join("repo"))?;
        fixture.assert_held_on_every_path(&first, &holder, "req-1")?;

        // Another directory takes the recorded path. It is not the held one,
        // but the path is still the one the session was given.
        std::fs::create_dir(&root)?;
        fixture.assert_held_on_every_path(&first, &holder, "req-1")?;
        fixture.assert_held_on_every_path(&root, &holder, "req-1")?;

        std::fs::rename(first.join("repo"), second.join("repo"))?;
        fixture.assert_held_on_every_path(&second, &holder, "req-1")?;
        // It left the first parent, so that one is free again.
        let launched = fixture.post_session(&first)?;
        assert_eq!(launched.status, 201, "{}", launched.body);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_new_parent_is_recognized_by_any_spelling_and_is_never_listed() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new()?;
        let root = fixture.root("here/repo")?;
        let parent = fixture.root("There")?;
        let alias = fixture.temp.path().join("alias");
        std::os::unix::fs::symlink(&parent, &alias)?;
        let holder = fixture.hold_through_a_restart("req-1", &root)?;
        std::fs::rename(&root, parent.join("repo"))?;

        // Search permission without read permission: admission can pass
        // through the requested directory but cannot list it, so finding the
        // project does not depend on what else is there.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o311))?;
        assert!(std::fs::read_dir(&parent).is_err());
        let mut spellings = vec![parent.clone(), alias];
        // The default macOS volume ignores case.
        let other_case = fixture.temp.path().join("tHERE");
        if other_case.is_dir() {
            spellings.push(other_case);
        }
        let held = spellings
            .iter()
            .try_for_each(|root| fixture.assert_held_on_every_path(root, &holder, "req-1"));
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))?;
        held
    }

    /// macOS gives the device number of a volume that was detached to the
    /// next one attached, so a held identity can name an unrelated directory
    /// there.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_held_identity_is_not_looked_up_once_its_volume_is_gone() -> Result<()> {
        let fixture = Fixture::new()?;
        let unrelated = dir_id(&fixture.root("other/proj")?).expect("identity");
        let other = RootKey::new(crate::project::canonical_project_root(
            &fixture.root("other")?,
        )?);
        let held = unrelated.encode();

        // The recorded path is on another volume now. `/dev` always is one.
        let elsewhere = dir_id(Path::new("/dev")).expect("identity");
        assert_ne!(elsewhere.volume, unrelated.volume);
        assert!(!other.conflicts_with_hold(Path::new("/dev/detached/here/repo"), Some(&held)));

        // While the recorded path is still on that volume, the identity does
        // name the held directory.
        let recorded = fixture.root("here")?.join("repo");
        assert!(other.conflicts_with_hold(&recorded, Some(&held)));
        Ok(())
    }

    #[test]
    fn a_held_project_that_was_deleted_holds_only_its_recorded_path() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("here/repo")?;
        let above = fixture.root("here")?;
        let elsewhere = fixture.root("there")?;
        let (held, _) = fixture.send(&fixture.request("req-1", &root))?;
        let holder = session_id(&held);
        fixture.set_status(&holder, "orphaned")?;
        std::fs::remove_dir(&root)?;

        // A directory that is nowhere cannot be inside another root, so an
        // unrelated one stays free. The recorded path is still held.
        fixture.assert_reserved(&fixture.post_session(&above)?, &holder, "req-1");
        let launched = fixture.post_session(&elsewhere)?;
        assert_eq!(launched.status, 201, "{}", launched.body);
        Ok(())
    }

    #[test]
    fn a_reused_session_id_inherits_no_hold_and_no_attribution() -> Result<()> {
        let fixture = Fixture::new()?;
        let root = fixture.root("repo")?;
        let other = fixture.root("other")?;
        let request = fixture.request("req-1", &root);
        let (first, _) = fixture.send(&request)?;
        let id = session_id(&first);
        fixture.set_status(&id, "completed")?;
        store::sacrifice_session(&fixture.conn()?, &id)?;

        // External registration lets the caller choose the id.
        let registered = fixture.register_external(&id, &other)?;
        assert_eq!(registered.status, 201, "{}", registered.body);
        let read = crate::api::handle_request(
            "GET",
            &format!("/api/v1/sessions/{id}"),
            &fixture.home(),
            None,
        )?;
        assert_eq!(body(&read)["status"], "running");
        assert!(body(&read).get("dispatch").is_none(), "{}", read.body);

        // The old reservation does not come back to life on the old root.
        let (admitted, _) = fixture.send(&fixture.request("req-2", &root))?;
        assert_eq!(admitted.status, 201, "{}", admitted.body);
        assert!(release(&fixture.conn()?, &id, "2026-12-15T12:00:00Z").is_err());
        // The original request still cannot launch twice.
        let (gone, launches) = fixture.send(&request)?;
        assert_eq!(error_code(&gone), "dispatch_request_conflict");
        assert!(launches.is_empty());
        Ok(())
    }

    /// Admission is decided under the store's write lock. A launch that
    /// arrives while another admission is uncommitted waits for it and then
    /// sees it. A check made outside the lock would read nothing, wait only
    /// for its own write, and admit both.
    #[test]
    fn a_launch_waits_for_an_admission_in_progress_and_then_sees_it() -> Result<()> {
        // A dispatch is being admitted; an ordinary launch arrives.
        let fixture = std::sync::Arc::new(Fixture::new()?);
        let root = fixture.root("repo")?;
        let root_text = root.to_string_lossy().into_owned();
        let conn = fixture.conn()?;
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let held = fixture.record("held", &root_text, "running");
        store::insert_session(&tx, &held)?;
        tx.execute(
            "INSERT INTO dispatch_reservations (
                session_id, request_id, request_digest, caller_familiar_id, familiar_id,
                permission, project_root, reserved_at
             ) VALUES ('held', 'req-held', 'digest', 'nova', 'cody', 'read-only', ?1, ?2)",
            params![root_text, held.created_at],
        )?;
        let waiting = {
            let (fixture, root) = (fixture.clone(), root.clone());
            std::thread::spawn(move || fixture.post_session(&root))
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        tx.commit()?;
        let refused = waiting.join().expect("launch thread")?;
        fixture.assert_reserved(&refused, "held", "req-held");

        // An ordinary launch is being admitted; a dispatch arrives.
        let fixture = std::sync::Arc::new(Fixture::new()?);
        let root = fixture.root("repo")?;
        let root_text = root.to_string_lossy().into_owned();
        let conn = fixture.conn()?;
        let tx =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        store::insert_session(&tx, &fixture.record("ordinary", &root_text, "running"))?;
        let waiting = {
            let (fixture, root) = (fixture.clone(), root.clone());
            std::thread::spawn(move || {
                fixture
                    .send(&fixture.request("req-1", &root))
                    .map(|(response, launches)| (response, launches.len()))
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(300));
        tx.commit()?;
        let (refused, launched) = waiting.join().expect("dispatch thread")?;
        assert_eq!(refused.status, 409, "{}", refused.body);
        assert_eq!(
            body(&refused)["error"]["details"],
            json!({ "sessionId": "ordinary" })
        );
        assert_eq!(launched, 0);
        Ok(())
    }
}
