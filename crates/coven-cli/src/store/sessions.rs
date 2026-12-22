use super::*;

/// Runs `insert` for `record` unless a dispatch holds its project root
/// (#2095). The check and the insert share one transaction: the caller's
/// when there is one, otherwise an `IMMEDIATE` one opened here. Every caller
/// that brings its own opens it `IMMEDIATE`; a deferred one would stay
/// correct, because SQLite refuses to upgrade a read that another writer has
/// since overtaken, but it would fail instead of waiting.
/// `Existing::Kept` is the idempotent insert, which leaves a row that is
/// already there alone and so has nothing to refuse.
pub(super) fn admit_session<T>(
    conn: &Connection,
    record: &SessionRecord,
    existing: Existing,
    insert: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let admit = || -> Result<T> {
        let kept = existing == Existing::Kept
            && conn
                .query_row(
                    "SELECT 1 FROM sessions WHERE id = ?1",
                    params![record.id],
                    |_| Ok(()),
                )
                .optional()
                .with_context(|| format!("failed to look up session {}", record.id))?
                .is_some();
        if !kept {
            crate::dispatch::ensure_root_unreserved(conn, record)?;
        }
        insert()
    };
    if !conn.is_autocommit() {
        return admit();
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
        .with_context(|| format!("failed to begin admission of session {}", record.id))?;
    let value = admit()?;
    tx.commit()
        .with_context(|| format!("failed to commit session {}", record.id))?;
    Ok(value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Existing {
    /// A row with this id is an error the insert itself reports.
    Rejected,
    /// A row with this id is kept as it is.
    Kept,
}

pub fn insert_session(conn: &Connection, record: &SessionRecord) -> Result<()> {
    admit_session(conn, record, Existing::Rejected, || {
        insert_session_row(conn, record)
    })
}

pub(super) fn insert_session_row(conn: &Connection, record: &SessionRecord) -> Result<()> {
    let labels_json: Option<String> = if record.labels.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&record.labels).context("failed to serialize session labels")?)
    };
    let execution_binding_json: Option<String> = record
        .execution_binding
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("failed to serialize session execution binding")?;
    conn.execute(
        "INSERT INTO sessions (
            id, project_root, harness, title, status, exit_code, archived_at,
            created_at, updated_at, conversation_id, labels, visibility, familiar_id,
            external, transcript_path, execution_binding_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        params![
            &record.id,
            &record.project_root,
            &record.harness,
            &record.title,
            &record.status,
            record.exit_code,
            &record.archived_at,
            &record.created_at,
            &record.updated_at,
            &record.conversation_id,
            labels_json,
            &record.visibility,
            &record.familiar_id,
            record.external as i32,
            &record.transcript_path,
            execution_binding_json,
        ],
    )
    .with_context(|| format!("failed to insert session {}", record.id))?;

    Ok(())
}

pub fn insert_session_if_absent(conn: &Connection, record: &SessionRecord) -> Result<bool> {
    admit_session(conn, record, Existing::Kept, || {
        insert_session_row_if_absent(conn, record)
    })
}

pub(super) fn insert_session_row_if_absent(
    conn: &Connection,
    record: &SessionRecord,
) -> Result<bool> {
    let labels_json: Option<String> = if record.labels.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&record.labels).context("failed to serialize session labels")?)
    };
    let execution_binding_json: Option<String> = record
        .execution_binding
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .context("failed to serialize session execution binding")?;
    let affected = conn
        .execute(
            "INSERT OR IGNORE INTO sessions (
                id, project_root, harness, title, status, exit_code, archived_at,
                created_at, updated_at, conversation_id, labels, visibility, familiar_id,
                external, transcript_path, execution_binding_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                &record.id,
                &record.project_root,
                &record.harness,
                &record.title,
                &record.status,
                record.exit_code,
                &record.archived_at,
                &record.created_at,
                &record.updated_at,
                &record.conversation_id,
                labels_json,
                &record.visibility,
                &record.familiar_id,
                record.external as i32,
                &record.transcript_path,
                execution_binding_json,
            ],
        )
        .with_context(|| format!("failed to upsert session {}", record.id))?;
    Ok(affected > 0)
}

pub fn update_session_status(
    conn: &Connection,
    session_id: &str,
    status: &str,
    exit_code: Option<i32>,
    updated_at: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE sessions
         SET status = ?2,
             exit_code = ?3,
             updated_at = ?4
         WHERE id = ?1",
        params![session_id, status, exit_code, updated_at],
    )
    .with_context(|| format!("failed to update session {session_id}"))?;

    Ok(())
}

pub fn update_session_status_if_current(
    conn: &Connection,
    session_id: &str,
    current_status: &str,
    status: &str,
    exit_code: Option<i32>,
    updated_at: &str,
) -> Result<bool> {
    let affected = conn
        .execute(
            "UPDATE sessions
             SET status = ?3,
                 exit_code = ?4,
                 updated_at = ?5
             WHERE id = ?1 AND status = ?2",
            params![session_id, current_status, status, exit_code, updated_at],
        )
        .with_context(|| format!("failed to update session {session_id}"))?;

    Ok(affected > 0)
}

pub fn update_session_terminal_if_active(
    conn: &Connection,
    session_id: &str,
    status: &str,
    exit_code: Option<i32>,
    updated_at: &str,
) -> Result<bool> {
    if !matches!(
        status,
        "completed" | "failed" | "cancelled" | "killed" | "idle" | "orphaned"
    ) {
        bail!("invalid terminal session status `{status}`");
    }
    let affected = conn
        .execute(
            "UPDATE sessions
             SET status = ?2, exit_code = ?3, updated_at = ?4
             WHERE id = ?1 AND status IN ('created', 'running', 'orphaned')",
            params![session_id, status, exit_code, updated_at],
        )
        .with_context(|| format!("failed to update session {session_id}"))?;
    Ok(affected > 0)
}

/// Persist the harness-native id that continues a multi-turn conversation.
///
/// Coven's `id` remains the stable ledger/session id exposed to callers.
/// Harnesses such as Codex mint a different id for their own resume API, so
/// callers can safely keep passing the Coven id while the runner resolves the
/// native conversation id internally.
pub fn update_session_conversation_id(
    conn: &Connection,
    session_id: &str,
    conversation_id: &str,
    updated_at: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE sessions
         SET conversation_id = ?2,
             updated_at = ?3
         WHERE id = ?1",
        params![session_id, conversation_id, updated_at],
    )
    .with_context(|| format!("failed to update conversation id for session {session_id}"))?;

    Ok(())
}

pub fn mark_running_sessions_orphaned(conn: &Connection, updated_at: &str) -> Result<usize> {
    // Snapshot IDs before probing. A direct launch starting during recovery
    // either owns its lock already or is outside this snapshot. Recheck
    // status and external ownership in the write, permitting a racing exit.
    let mut query =
        conn.prepare("SELECT id FROM sessions WHERE status = 'running' AND external = 0")?;
    let ids = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut updated = 0;
    for id in ids {
        updated += direct_owner::recover(conn, &id, || {
            Ok(usize::from(mark_session_orphaned_if_running(
                conn, &id, updated_at,
            )?))
        })?;
    }
    Ok(updated)
}

/// Guarded write shared by startup recovery and the daemon's own live
/// sweep (#1196). Callers establish loss of ownership first. Recheck the
/// status and external flag so a racing completion or external owner wins.
/// Returns whether the row changed.
pub fn mark_session_orphaned_if_running(
    conn: &Connection,
    id: &str,
    updated_at: &str,
) -> Result<bool> {
    let updated = conn
        .execute(
            "UPDATE sessions
             SET status = 'orphaned',
                 updated_at = ?2
             WHERE id = ?1
               AND status = 'running'
               AND external = 0",
            params![id, updated_at],
        )
        .context("failed to mark session orphaned")?;
    Ok(updated == 1)
}

/// Companion reaper to [`mark_running_sessions_orphaned`]: `coven run`
/// inserts the session row as `created` and only flips it to `running`
/// right before launching the harness. A run process that dies between
/// those two writes (fork exhaustion, missing adapter, crash) leaves a row
/// no process owns. Check direct ownership as well as age. Rows created before the
/// cutoff become `failed`; newer rows stay untouched so a slow-but-live
/// launch is never clobbered. Launch adoptions, historical reservations, and
/// correlated automation runs are durable ownership evidence, so those rows
/// are excluded regardless of age.
pub fn mark_stale_created_sessions_failed(
    conn: &Connection,
    created_before: &str,
    updated_at: &str,
) -> Result<usize> {
    let mut query = conn.prepare(
        "SELECT id FROM sessions WHERE status = 'created' AND created_at < ?1 AND external = 0",
    )?;
    let ids = query
        .query_map([created_before], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut updated = 0;
    for id in ids {
        updated += direct_owner::recover(conn, &id, || {
            conn.execute(
                "UPDATE sessions
                 SET status = 'failed',
                     updated_at = ?2
                 WHERE id = ?3 AND external = 0 AND status = 'created' AND created_at < ?1
                   AND NOT EXISTS (
                     SELECT 1 FROM request_adoptions
                     WHERE request_adoptions.session_id = sessions.id
                      AND request_adoptions.operation = 'launch'
                   )
                   AND NOT EXISTS (
                     SELECT 1 FROM automation_runs
                     WHERE automation_runs.session_id = sessions.id
                       AND automation_runs.status = 'running'
                   )",
                params![created_before, updated_at, id],
            )
            .context("failed to mark stale created sessions failed")
        })?;
    }
    Ok(updated)
}

pub fn get_session(conn: &Connection, session_id: &str) -> Result<Option<SessionRecord>> {
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT
                {SESSION_COLUMNS}
            FROM sessions
            WHERE id = ?1",
        ))
        .context("failed to prepare session lookup query")?;

    statement
        .query_row(params![session_id], session_record_from_row)
        .optional()
        .with_context(|| format!("failed to read session {session_id}"))
}

/// Resolve the most recently updated ledger row for a harness-native
/// conversation id. This keeps `--continue <Codex thread id>` compatible with
/// callers that persist the native id instead of Coven's ledger id.
pub fn get_latest_session_by_conversation_id(
    conn: &Connection,
    conversation_id: &str,
) -> Result<Option<SessionRecord>> {
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT
                {SESSION_COLUMNS}
            FROM sessions
            WHERE conversation_id = ?1
            ORDER BY updated_at DESC, created_at DESC
            LIMIT 1",
        ))
        .context("failed to prepare conversation session lookup query")?;

    statement
        .query_row(params![conversation_id], session_record_from_row)
        .optional()
        .with_context(|| format!("failed to read conversation {conversation_id}"))
}

pub fn list_sessions(conn: &Connection) -> Result<Vec<SessionRecord>> {
    list_sessions_with_archive_filter(conn, false)
}

/// Count open sessions without sorting or retaining history. Decode every
/// unarchived row as the list route does, including closed sessions, so a
/// corrupt record still fails the overview.
pub(crate) fn open_session_summary(conn: &Connection) -> Result<(u32, HashSet<String>)> {
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT {SESSION_COLUMNS} FROM sessions WHERE archived_at IS NULL"
        ))
        .context("failed to prepare session list query")?;
    let sessions = statement
        .query_map([], session_record_from_row)
        .context("failed to query sessions")?;
    let mut count = 0usize;
    let mut familiars = HashSet::new();
    for row in sessions {
        let session = row.context("failed to read sessions")?;
        if matches!(session.status.as_str(), "running" | "active") {
            count += 1;
            if let Some(id) = session.familiar_id {
                familiars.insert(id);
            }
        }
    }
    Ok((count as u32, familiars))
}

pub fn list_sessions_including_archived(conn: &Connection) -> Result<Vec<SessionRecord>> {
    list_sessions_with_archive_filter(conn, true)
}

#[derive(Debug, Clone, Copy)]
pub struct SessionListQuery<'a> {
    pub limit: usize,
    pub cursor: Option<&'a str>,
    pub include_archived: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPage {
    pub sessions: Vec<SessionRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SessionCursor {
    pub(super) created_at: String,
    pub(super) id: String,
}

pub(super) fn session_page_sql(include_archived: bool, has_cursor: bool) -> String {
    let archive_filter = if include_archived {
        ""
    } else {
        "WHERE archived_at IS NULL"
    };
    let cursor_filter = if has_cursor {
        if include_archived {
            "WHERE (created_at, id) < (?1, ?2)"
        } else {
            "AND (created_at, id) < (?1, ?2)"
        }
    } else {
        ""
    };
    format!(
        "SELECT
            {SESSION_COLUMNS}
        FROM sessions
        {archive_filter}
        {cursor_filter}
        ORDER BY created_at DESC, id DESC
        LIMIT ?3"
    )
}

pub fn list_session_page(conn: &Connection, query: SessionListQuery<'_>) -> Result<SessionPage> {
    if query.limit == 0 || query.limit > MAX_SESSION_PAGE_LIMIT {
        anyhow::bail!(
            "session page limit must be between 1 and {MAX_SESSION_PAGE_LIMIT}, got {}",
            query.limit
        );
    }
    let cursor = query.cursor.map(decode_session_cursor).transpose()?;
    let sql = session_page_sql(query.include_archived, cursor.is_some());
    let mut statement = conn
        .prepare_cached(&sql)
        .context("failed to prepare paginated session list query")?;
    let limit = i64::try_from(query.limit + 1).expect("bounded session page limit fits i64");
    let mut sessions = match cursor {
        Some(cursor) => statement
            .query_map(
                params![cursor.created_at, cursor.id, limit],
                session_record_from_row,
            )
            .context("failed to query paginated sessions")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read paginated sessions")?,
        None => statement
            .query_map(params!["", "", limit], session_record_from_row)
            .context("failed to query paginated sessions")?
            .collect::<std::result::Result<Vec<_>, _>>()
            .context("failed to read paginated sessions")?,
    };
    let has_next_page = sessions.len() > query.limit;
    sessions.truncate(query.limit);
    let next_cursor = has_next_page
        .then(|| sessions.last())
        .flatten()
        .map(encode_session_cursor)
        .transpose()?;
    Ok(SessionPage {
        sessions,
        next_cursor,
    })
}

pub(super) fn encode_session_cursor(session: &SessionRecord) -> Result<String> {
    let cursor = SessionCursor {
        created_at: session.created_at.clone(),
        id: session.id.clone(),
    };
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&cursor).context("failed to encode session cursor")?))
}

pub(super) fn decode_session_cursor(cursor: &str) -> Result<SessionCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .context("session cursor is not valid URL-safe base64")?;
    serde_json::from_slice(&bytes).context("session cursor is malformed")
}

pub fn validate_session_cursor(cursor: &str) -> Result<()> {
    decode_session_cursor(cursor).map(|_| ())
}

pub(super) fn list_sessions_with_archive_filter(
    conn: &Connection,
    include_archived: bool,
) -> Result<Vec<SessionRecord>> {
    let archive_filter = if include_archived {
        ""
    } else {
        "WHERE archived_at IS NULL"
    };
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT
                {SESSION_COLUMNS}
            FROM sessions
            {archive_filter}
            ORDER BY created_at DESC, id DESC",
        ))
        .context("failed to prepare session list query")?;

    let sessions = statement
        .query_map([], session_record_from_row)
        .context("failed to query sessions")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read sessions")?;

    Ok(sessions)
}

// NOTE: column ORDER here must stay in sync with the positional indices in
// `session_record_from_row`; append new columns at the END only.
pub(super) const SESSION_COLUMNS: &str = "id,
                project_root,
                harness,
                title,
                status,
                exit_code,
                archived_at,
                created_at,
                updated_at,
                conversation_id,
                labels,
                visibility,
                familiar_id,
                external,
                transcript_path,
                execution_binding_json";

/// Deserializes and fully validates a non-null stored `execution_binding_json`
/// value. Never returns a partially-trusted binding: invalid JSON, an
/// unsupported contract, or an invalid digest/shape are all reported as a
/// conversion failure rather than silently collapsing to `None`. Deliberately
/// does not recheck expiry — that is a launch-time/read-time policy decision
/// for callers, not a store invariant.
pub(super) fn parse_stored_execution_binding(
    raw: &str,
) -> Result<crate::execution_binding::ExecutionBinding, Box<dyn std::error::Error + Send + Sync>> {
    let value: serde_json::Value = serde_json::from_str(raw)?;
    crate::execution_binding::parse(&value).map_err(|err| Box::new(err) as _)
}

pub(super) const REQUEST_ADOPTION_COLUMNS: &str = "id,
    adoption_key,
    contract,
    operation,
    request_digest,
    session_id,
    execution_binding_json,
    principal_ref,
    project_digest,
    graph_id,
    node_id,
    attempt_id,
    adopted_at";

#[derive(Debug)]
pub(super) struct RawRequestAdoptionRecord {
    pub(super) id: String,
    pub(super) adoption_key: Option<String>,
    pub(super) contract: Option<String>,
    pub(super) operation: String,
    pub(super) request_digest: String,
    pub(super) session_id: String,
    pub(super) execution_binding_json: String,
    pub(super) principal_ref: Option<String>,
    pub(super) project_digest: Option<String>,
    pub(super) graph_id: Option<String>,
    pub(super) node_id: Option<String>,
    pub(super) attempt_id: Option<String>,
    pub(super) adopted_at: String,
}

pub(super) fn raw_request_adoption_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<RawRequestAdoptionRecord> {
    Ok(RawRequestAdoptionRecord {
        id: row.get(0)?,
        adoption_key: row.get(1)?,
        contract: row.get(2)?,
        operation: row.get(3)?,
        request_digest: row.get(4)?,
        session_id: row.get(5)?,
        execution_binding_json: row.get(6)?,
        principal_ref: row.get(7)?,
        project_digest: row.get(8)?,
        graph_id: row.get(9)?,
        node_id: row.get(10)?,
        attempt_id: row.get(11)?,
        adopted_at: row.get(12)?,
    })
}

pub(super) fn valid_request_digest(value: &str) -> bool {
    value.len() == 71
        && value.starts_with("sha256:")
        && value[7..]
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn invalid_stored_request_adoption(field: &'static str) -> anyhow::Error {
    anyhow::anyhow!("invalid stored request adoption at {field}")
}

pub(super) fn strict_request_adoption_record(
    conn: &Connection,
    raw: RawRequestAdoptionRecord,
) -> Result<RequestAdoptionRecord> {
    let operation = match raw.operation.as_str() {
        "launch" => RequestAdoptionOperation::Launch,
        "input" => RequestAdoptionOperation::Input,
        _ => return Err(invalid_stored_request_adoption("operation")),
    };
    if !valid_request_digest(&raw.request_digest) {
        return Err(invalid_stored_request_adoption(
            "requestAdoption.requestDigest",
        ));
    }

    match (&raw.adoption_key, &raw.contract) {
        (None, None) if operation == RequestAdoptionOperation::Launch => {}
        (Some(key), Some(contract)) => {
            crate::request_adoption::RequestAdoption {
                contract: contract.clone(),
                key: key.clone(),
                request_digest: raw.request_digest.clone(),
            }
            .validate()
            .map_err(|_| invalid_stored_request_adoption("requestAdoption"))?;
        }
        _ => return Err(invalid_stored_request_adoption("requestAdoption")),
    }
    if operation == RequestAdoptionOperation::Input && raw.adoption_key.is_none() {
        return Err(invalid_stored_request_adoption("requestAdoption.key"));
    }

    let binding = parse_stored_execution_binding(&raw.execution_binding_json)
        .map_err(|_| invalid_stored_request_adoption("executionBinding"))?;
    let deterministic_json = serde_json::to_string(&binding)
        .context("failed to serialize stored request adoption execution binding")?;
    if deterministic_json != raw.execution_binding_json {
        return Err(invalid_stored_request_adoption("executionBinding"));
    }

    match operation {
        RequestAdoptionOperation::Launch => {
            let scope_matches = raw.principal_ref.as_deref() == Some(&binding.principal_ref)
                && raw.project_digest.as_deref() == Some(&binding.project_digest)
                && raw.graph_id.as_deref() == Some(&binding.graph_id)
                && raw.node_id.as_deref() == Some(&binding.node_id)
                && raw.attempt_id.as_deref() == Some(&binding.attempt_id);
            if !scope_matches {
                return Err(invalid_stored_request_adoption(
                    "executionBinding.attemptId",
                ));
            }
            if raw.request_digest != binding.request_digest {
                return Err(invalid_stored_request_adoption(
                    "requestAdoption.requestDigest",
                ));
            }
        }
        RequestAdoptionOperation::Input => {
            if raw.principal_ref.is_some()
                || raw.project_digest.is_some()
                || raw.graph_id.is_some()
                || raw.node_id.is_some()
                || raw.attempt_id.is_some()
            {
                return Err(invalid_stored_request_adoption("executionBinding"));
            }
        }
    }

    let session_binding = conn
        .query_row(
            "SELECT execution_binding_json FROM sessions WHERE id = ?1",
            [&raw.session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .context("failed to validate request adoption session")?;
    match session_binding {
        Some(Some(stored)) if stored == raw.execution_binding_json => {}
        _ => return Err(invalid_stored_request_adoption("sessionId")),
    }

    Ok(RequestAdoptionRecord {
        id: raw.id,
        adoption_key: raw.adoption_key,
        contract: raw.contract,
        operation,
        request_digest: raw.request_digest,
        session_id: raw.session_id,
        execution_binding_json: raw.execution_binding_json,
        principal_ref: raw.principal_ref,
        project_digest: raw.project_digest,
        graph_id: raw.graph_id,
        node_id: raw.node_id,
        attempt_id: raw.attempt_id,
        adopted_at: raw.adopted_at,
    })
}

pub(super) fn load_request_adoption<P>(
    conn: &Connection,
    predicate: &str,
    params: P,
) -> Result<Option<RequestAdoptionRecord>>
where
    P: rusqlite::Params,
{
    let sql = format!(
        "SELECT {REQUEST_ADOPTION_COLUMNS}
         FROM request_adoptions
         WHERE {predicate}
         LIMIT 1"
    );
    let raw = conn
        .query_row(&sql, params, raw_request_adoption_from_row)
        .optional()
        .context("failed to read request adoption")?;
    raw.map(|record| strict_request_adoption_record(conn, record))
        .transpose()
}

pub(crate) fn load_request_adoption_by_key(
    conn: &Connection,
    adoption_key: &str,
) -> Result<Option<RequestAdoptionRecord>> {
    load_request_adoption(conn, "adoption_key = ?1", [adoption_key])
}

pub(crate) fn load_launch_adoption_by_scope(
    conn: &Connection,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<Option<RequestAdoptionRecord>> {
    load_request_adoption(
        conn,
        "operation = 'launch'
         AND principal_ref = ?1
         AND project_digest = ?2
         AND graph_id = ?3
         AND node_id = ?4
         AND attempt_id = ?5",
        params![
            &binding.principal_ref,
            &binding.project_digest,
            &binding.graph_id,
            &binding.node_id,
            &binding.attempt_id,
        ],
    )
}

pub(super) fn load_launch_adoption_for_session(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<RequestAdoptionRecord>> {
    load_request_adoption(
        conn,
        "operation = 'launch' AND session_id = ?1",
        [session_id],
    )
}

pub(crate) fn load_request_adoption_by_id(
    conn: &Connection,
    adoption_id: &str,
) -> Result<Option<RequestAdoptionRecord>> {
    load_request_adoption(conn, "id = ?1", [adoption_id])
}

// O3 forbids leaking ledger session ids (or any other retained identity —
// adoption id/key/digest/binding) into errors and diagnostics. `get_session`'s
// error path interpolates the session id into its message (see
// `failed to read session {session_id}`), so any lookup or readback failure
// at this shared replay boundary — used by both `resolve_launch_adoption`
// and `resolve_input_adoption` — is replaced with a static internal error
// rather than propagated. Adding context on top would not be enough: the
// original message would still render in the debug/`{:#}` chain, so the
// source error is discarded, not wrapped.
pub(super) fn replay_resolution(
    conn: &Connection,
    record: RequestAdoptionRecord,
) -> Result<AdoptionResolution> {
    let session = get_session(conn, &record.session_id)
        .map_err(|_| invalid_stored_request_adoption("sessionId"))?
        .ok_or_else(|| invalid_stored_request_adoption("sessionId"))?;
    Ok(AdoptionResolution::Replay {
        adoption_id: record.id,
        session,
    })
}

// O3 contract §6: a row matched by the submitted global adoption key that is
// not an exact replay is a key collision. The response must report only
// `requestAdoption.key` — it must not leak which hidden identity member
// (contract, operation, digest, session, or binding) actually differs.
// Distinct scope from a *different* key colliding with an in-flight launch
// attempt (see `load_launch_adoption_by_scope`), which stays reported at
// `executionBinding.attemptId`.
pub(crate) fn keyed_adoption_mismatch(
    record: &RequestAdoptionRecord,
    operation: RequestAdoptionOperation,
    session_id: Option<&str>,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<Option<&'static str>> {
    if record.operation != operation {
        return Ok(Some("requestAdoption.key"));
    }
    if record.contract.as_deref() != Some(request.contract.as_str()) {
        return Ok(Some("requestAdoption.key"));
    }
    if record.request_digest != request.request_digest {
        return Ok(Some("requestAdoption.key"));
    }
    if operation == RequestAdoptionOperation::Input
        && record.session_id != session_id.expect("input resolution supplies session id")
    {
        return Ok(Some("requestAdoption.key"));
    }
    let stored_binding = parse_stored_execution_binding(&record.execution_binding_json)
        .map_err(|_| invalid_stored_request_adoption("executionBinding"))?;
    if stored_binding.first_mismatch_path(binding).is_some() {
        return Ok(Some("requestAdoption.key"));
    }
    Ok(None)
}

#[cfg(test)]
thread_local! {
    // The exact key-miss/scope-read seam needed to reproduce a split-view
    // resolver without exposing a production hook.
    static LAUNCH_ADOPTION_KEY_MISS_TEST_HOOK:
        std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn set_launch_adoption_key_miss_test_hook(hook: Option<Box<dyn FnOnce()>>) {
    LAUNCH_ADOPTION_KEY_MISS_TEST_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(test)]
pub(super) fn launch_adoption_key_miss_test_hook() {
    let hook = LAUNCH_ADOPTION_KEY_MISS_TEST_HOOK.with(|cell| cell.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

#[cfg(test)]
pub fn resolve_launch_adoption(
    conn: &Connection,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<AdoptionResolution> {
    resolve_launch_adoption_with_authority(conn, request, binding, None)
}

pub fn resolve_launch_adoption_with_authority(
    conn: &Connection,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<AdoptionResolution> {
    if let Some(expected) = expected_authority_id {
        match crate::adoption_resolution::store::check_authority(conn, expected) {
            Ok(()) => {}
            Err(crate::adoption_resolution::ResolutionError::AuthorityLost) => {
                return Ok(AdoptionResolution::AuthorityLost)
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(record) = load_request_adoption_by_key(conn, &request.key)? {
        if let Some(field) = keyed_adoption_mismatch(
            &record,
            RequestAdoptionOperation::Launch,
            None,
            request,
            binding,
        )? {
            return Ok(AdoptionResolution::Conflict { field });
        }
        return replay_resolution(conn, record);
    }
    #[cfg(test)]
    launch_adoption_key_miss_test_hook();
    let exclusion = exclusion_admission_resolution(
        conn,
        RequestAdoptionOperation::Launch,
        None,
        request,
        binding,
    )?;
    if !matches!(exclusion, AdoptionResolution::Absent) {
        return Ok(exclusion);
    }
    if load_launch_adoption_by_scope(conn, binding)?.is_some() {
        return Ok(AdoptionResolution::Conflict {
            field: "executionBinding.attemptId",
        });
    }
    Ok(AdoptionResolution::Absent)
}

#[cfg(test)]
pub fn resolve_input_adoption(
    conn: &Connection,
    session_id: &str,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<AdoptionResolution> {
    resolve_input_adoption_with_authority(conn, session_id, request, binding, None)
}

pub fn resolve_input_adoption_with_authority(
    conn: &Connection,
    session_id: &str,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<AdoptionResolution> {
    if let Some(expected) = expected_authority_id {
        match crate::adoption_resolution::store::check_authority(conn, expected) {
            Ok(()) => {}
            Err(crate::adoption_resolution::ResolutionError::AuthorityLost) => {
                return Ok(AdoptionResolution::AuthorityLost)
            }
            Err(error) => return Err(error.into()),
        }
    }
    let Some(record) = load_request_adoption_by_key(conn, &request.key)? else {
        return exclusion_admission_resolution(
            conn,
            RequestAdoptionOperation::Input,
            Some(session_id),
            request,
            binding,
        );
    };
    if let Some(field) = keyed_adoption_mismatch(
        &record,
        RequestAdoptionOperation::Input,
        Some(session_id),
        request,
        binding,
    )? {
        return Ok(AdoptionResolution::Conflict { field });
    }
    replay_resolution(conn, record)
}

pub(super) fn exclusion_admission_resolution(
    conn: &Connection,
    operation: RequestAdoptionOperation,
    session_id: Option<&str>,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<AdoptionResolution> {
    use crate::adoption_resolution::ResolutionError;
    match crate::adoption_resolution::store::exclusion_denial(
        conn, operation, session_id, request, binding,
    )? {
        None => Ok(AdoptionResolution::Absent),
        Some(ResolutionError::Fenced) => Ok(AdoptionResolution::Fenced),
        Some(ResolutionError::AuthorityLost) => Ok(AdoptionResolution::AuthorityLost),
        Some(ResolutionError::Conflict(field)) => Ok(AdoptionResolution::Conflict { field }),
        Some(error) => Err(error.into()),
    }
}

pub(super) fn validated_adoption_binding_json(
    conn: &Connection,
    session_id: &str,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
) -> Result<String> {
    request
        .validate()
        .context("invalid request adoption identity")?;
    binding
        .validate_shape()
        .context("invalid request adoption execution binding")?;
    let binding_json =
        serde_json::to_string(binding).context("failed to serialize request adoption binding")?;
    let session_binding = conn
        .query_row(
            "SELECT execution_binding_json FROM sessions WHERE id = ?1",
            [session_id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .context("failed to validate request adoption session binding")?;
    match session_binding {
        Some(Some(stored)) if stored == binding_json => Ok(binding_json),
        _ => bail!("request adoption session binding does not match"),
    }
}

pub fn insert_launch_adoption(
    conn: &Connection,
    adoption_id: &str,
    session_id: &str,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    adopted_at: &str,
) -> Result<()> {
    let binding_json = validated_adoption_binding_json(conn, session_id, request, binding)?;
    if request.request_digest != binding.request_digest {
        bail!("launch request adoption digest does not match execution binding");
    }
    conn.execute(
        "INSERT INTO request_adoptions (
            id, adoption_key, contract, operation, request_digest, session_id,
            execution_binding_json, principal_ref, project_digest, graph_id,
            node_id, attempt_id, adopted_at
         ) VALUES (
            ?1, ?2, ?3, 'launch', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12
         )",
        params![
            adoption_id,
            &request.key,
            &request.contract,
            &request.request_digest,
            session_id,
            binding_json,
            &binding.principal_ref,
            &binding.project_digest,
            &binding.graph_id,
            &binding.node_id,
            &binding.attempt_id,
            adopted_at,
        ],
    )
    .context("failed to insert launch request adoption")?;
    Ok(())
}

pub fn insert_input_adoption(
    conn: &Connection,
    adoption_id: &str,
    session_id: &str,
    request: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    adopted_at: &str,
) -> Result<()> {
    let binding_json = validated_adoption_binding_json(conn, session_id, request, binding)?;
    conn.execute(
        "INSERT INTO request_adoptions (
            id, adoption_key, contract, operation, request_digest, session_id,
            execution_binding_json, principal_ref, project_digest, graph_id,
            node_id, attempt_id, adopted_at
         ) VALUES (
            ?1, ?2, ?3, 'input', ?4, ?5, ?6, NULL, NULL, NULL, NULL, NULL, ?7
         )",
        params![
            adoption_id,
            &request.key,
            &request.contract,
            &request.request_digest,
            session_id,
            binding_json,
            adopted_at,
        ],
    )
    .context("failed to insert input request adoption")?;
    Ok(())
}

pub(super) fn session_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRecord> {
    let labels_str: Option<String> = row.get(10)?;
    let labels: Vec<String> = labels_str
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                10,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })?
        .unwrap_or_default();
    let visibility: String = row.get(11)?;
    let external_int: i32 = row.get(13)?;
    let execution_binding_json: Option<String> = row.get(15)?;
    let execution_binding = execution_binding_json
        .as_deref()
        .map(parse_stored_execution_binding)
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, err)
        })?;
    Ok(SessionRecord {
        id: row.get(0)?,
        project_root: row.get(1)?,
        harness: row.get(2)?,
        title: row.get(3)?,
        status: row.get(4)?,
        exit_code: row.get(5)?,
        archived_at: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
        conversation_id: row.get(9)?,
        familiar_id: row.get(12)?,
        execution_binding,
        labels,
        visibility,
        external: external_int != 0,
        transcript_path: row.get(14)?,
    })
}

pub fn archive_session(conn: &Connection, session_id: &str, archived_at: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions
         SET archived_at = ?2,
             updated_at = ?2
         WHERE id = ?1",
        params![session_id, archived_at],
    )
    .with_context(|| format!("failed to archive session {session_id}"))?;

    Ok(())
}

pub fn summon_session(conn: &Connection, session_id: &str, updated_at: &str) -> Result<()> {
    conn.execute(
        "UPDATE sessions
         SET archived_at = NULL,
             updated_at = ?2
         WHERE id = ?1",
        params![session_id, updated_at],
    )
    .with_context(|| format!("failed to summon session {session_id}"))?;

    Ok(())
}

pub(super) fn session_has_request_adoption(conn: &Connection, session_id: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM request_adoptions WHERE session_id = ?1
             UNION ALL SELECT 1 FROM adoption_exclusions WHERE session_id = ?1
         )",
        [session_id],
        |row| row.get(0),
    )
    .context("failed to check session adoption retention")
}

pub fn ensure_session_sacrificable(conn: &Connection, session_id: &str) -> Result<()> {
    let Some(session) = get_session(conn, session_id)? else {
        bail!("session `{session_id}` not found");
    };
    if session.status == crate::RUNNING_SESSION_STATUS {
        bail!("session `{session_id}` is still running; do not sacrifice live work");
    }
    if session_has_request_adoption(conn, session_id)? {
        return Err(AdoptionRetentionError.into());
    }
    Ok(())
}

pub(super) fn is_foreign_key_constraint(error: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(code, message) = error else {
        return false;
    };
    code.code == ErrorCode::ConstraintViolation
        && matches!(
            code.extended_code,
            rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY | rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
        )
        && message.as_deref() == Some("FOREIGN KEY constraint failed")
}

pub(super) fn sacrifice_session_with_pre_delete_hook<F>(
    conn: &Connection,
    session_id: &str,
    after_preflight: F,
) -> Result<()>
where
    F: FnOnce() -> Result<()>,
{
    ensure_session_sacrificable(conn, session_id)?;
    after_preflight()?;

    match conn.execute(
        "DELETE FROM sessions
         WHERE id = ?1 AND status != ?2",
        params![session_id, crate::RUNNING_SESSION_STATUS],
    ) {
        Ok(affected) if affected > 0 => Ok(()),
        Ok(_) => match get_session(conn, session_id)? {
            None => Ok(()),
            Some(session) => {
                ensure_session_sacrificable(conn, session_id)?;
                bail!(
                    "session `{session_id}` changed during sacrifice (current status: {}); retry",
                    session.status
                )
            }
        },
        Err(error)
            if is_foreign_key_constraint(&error)
                && session_has_request_adoption(conn, session_id)? =>
        {
            Err(AdoptionRetentionError.into())
        }
        Err(error) => {
            Err(error).with_context(|| format!("failed to sacrifice session {session_id}"))
        }
    }
}

pub fn sacrifice_session(conn: &Connection, session_id: &str) -> Result<()> {
    sacrifice_session_with_pre_delete_hook(conn, session_id, || Ok(()))
}

pub fn latest_active_for_project(
    conn: &Connection,
    project_root: &str,
    harness: &str,
) -> Result<Option<String>> {
    conn.query_row(
        "SELECT id FROM sessions
         WHERE project_root = ?1 AND harness = ?2 AND archived_at IS NULL
         ORDER BY created_at DESC
         LIMIT 1",
        params![project_root, harness],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .context("failed to query latest active session for project and harness")
}

pub(super) fn fts_literal_query(query: &str) -> Option<String> {
    let terms = query.split_whitespace().filter(|term| !term.is_empty());
    let mut out = Vec::new();
    for term in terms {
        out.push(format!("\"{}\"", term.replace('"', "\"\"")));
    }
    (!out.is_empty()).then(|| out.join(" "))
}

pub fn search_events(conn: &Connection, query: &str) -> Result<Vec<SearchHit>> {
    let Some(fts_query) = fts_literal_query(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn
        .prepare(
            "SELECT e.id, e.session_id, e.kind, snippet(events_fts, 0, '[', ']', '…', 16), e.created_at
             FROM events_fts
             JOIN events e ON e.rowid = events_fts.rowid
             WHERE events_fts MATCH ?1
             ORDER BY e.created_at DESC
             LIMIT 100",
        )
        .context("failed to prepare events_fts search")?;
    let rows = stmt
        .query_map([fts_query], |row| {
            Ok(SearchHit {
                event_id: row.get(0)?,
                session_id: row.get(1)?,
                kind: row.get(2)?,
                snippet: row.get(3)?,
                created_at: row.get(4)?,
            })
        })
        .context("failed to run events_fts search")?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.context("failed to read events_fts row")?);
    }
    Ok(out)
}

/// Maximum number of JSONL lines to read from an external transcript during
/// ingestion. Lines beyond this cap are silently dropped (the session will
/// still be marked as indexed so the cap applies only once, on first search).
pub(super) const TRANSCRIPT_INGEST_LINE_LIMIT: usize = 10_000;

/// Maximum total bytes of extracted text to index from a single transcript.
pub(super) const TRANSCRIPT_INGEST_BYTE_LIMIT: usize = 512 * 1024; // 512 KiB

/// Query for external sessions that have a transcript path but have not yet
/// been indexed into the FTS table. Returns (session_id, transcript_path) pairs.
pub fn list_uningest_external_sessions(conn: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, transcript_path
             FROM sessions
             WHERE external = 1
               AND transcript_path IS NOT NULL
               AND transcript_indexed_at IS NULL",
        )
        .context("failed to prepare un-ingested external session query")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .context("failed to query un-ingested external sessions")?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.context("failed to read un-ingested session row")?);
    }
    Ok(out)
}

/// Read an external session's engine JSONL transcript and index its text into
/// the events table (redacted, retention-bounded) so it becomes searchable.
///
/// # Design decisions
///
/// - **Index-once**: once `transcript_indexed_at` is set the function returns 0
///   immediately. Growing transcripts are not re-indexed (a follow-up task).
/// - **Missing file**: if the file does not exist yet (session still running but
///   the transcript hasn't been written) we return 0 and leave
///   `transcript_indexed_at` NULL so the next search will retry. If the file
///   exists but can't be read, we log a warning and return 0 without marking
///   as indexed (same retry-on-next-search semantics). Permanently missing files
///   are handled by a bounded retry: a caller willing to never retry can set
///   `transcript_indexed_at` themselves.
/// - **Bounds**: at most `TRANSCRIPT_INGEST_LINE_LIMIT` lines and
///   `TRANSCRIPT_INGEST_BYTE_LIMIT` bytes of extracted text are indexed. On
///   truncation a log message is emitted.
/// - **Text extraction**: each line is parsed as `serde_json::Value`. Text is
///   extracted using two heuristics (in priority order):
///     1. `message.content` array → each element with `type == "text"` yields
///        its `text` field. This covers the coven-code `TranscriptEntry` shape:
///        `{"type":"user"|"assistant","message":{"content":[{"type":"text","text":"…"}]}}`.
///     2. Top-level `text` string field (fallback for simpler shapes).
///
///   Lines with no extractable text are skipped.
/// - **Privacy**: text is inserted via `insert_event` which runs
///   `redact_payload_json_with_config` with `PrivacyConfig::default()` — same
///   path as normal daemon events. If `coven_home` is provided and has a
///   `privacy.toml`, the caller can instead use `insert_event_with_privacy`
///   directly; we accept the home dir here and dispatch accordingly.
///
/// Returns the number of event rows inserted.
pub fn ingest_external_transcript(
    conn: &Connection,
    session_id: &str,
    coven_home: &Path,
    now: &str,
) -> Result<usize> {
    use std::io::BufRead as _;

    // Load the session; bail if already indexed or not eligible.
    let session = match get_session(conn, session_id)? {
        Some(s) => s,
        None => return Ok(0),
    };
    if !session.external {
        return Ok(0);
    }
    let transcript_path = match &session.transcript_path {
        Some(p) => p.clone(),
        None => return Ok(0),
    };

    // Already indexed — skip.
    let already_indexed: Option<String> = conn
        .query_row(
            "SELECT transcript_indexed_at FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
        .context("failed to query transcript_indexed_at")?
        .flatten();
    if already_indexed.is_some() {
        return Ok(0);
    }

    // Open the transcript file. If it doesn't exist yet, return 0 without
    // marking as indexed so a future search will retry.
    let file = match std::fs::File::open(&transcript_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // File doesn't exist yet (session may still be starting). Retry later.
            return Ok(0);
        }
        Err(e) => {
            eprintln!(
                "warning: ingest_external_transcript: cannot open transcript \
                 {transcript_path}: {e}; will retry on next search"
            );
            return Ok(0);
        }
    };

    let reader = std::io::BufReader::new(file);
    let mut count = 0usize;
    let mut total_bytes = 0usize;
    let mut truncated = false;

    for (line_idx, line_result) in reader.lines().enumerate() {
        if line_idx >= TRANSCRIPT_INGEST_LINE_LIMIT {
            truncated = true;
            break;
        }
        let line = match line_result {
            Ok(l) => l,
            Err(e) => {
                eprintln!(
                    "warning: ingest_external_transcript: read error at line \
                     {line_idx} in {transcript_path}: {e}; skipping rest"
                );
                break;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue, // non-JSON line (e.g. header), skip
        };

        // Extract human-readable text from the parsed JSON.
        let texts = extract_transcript_texts(&value);
        for text in texts {
            if text.is_empty() {
                continue;
            }
            if total_bytes + text.len() > TRANSCRIPT_INGEST_BYTE_LIMIT {
                truncated = true;
                break;
            }
            total_bytes += text.len();

            let payload = serde_json::json!({ "text": text });
            let record = EventRecord {
                seq: 0,
                id: uuid::Uuid::new_v4().to_string(),
                session_id: session_id.to_string(),
                kind: "transcript_text".to_string(),
                payload_json: payload.to_string(),
                created_at: now.to_string(),
            };
            insert_event_with_privacy(conn, coven_home, &record)?;
            count += 1;
        }
        if truncated {
            break;
        }
    }

    if truncated {
        eprintln!(
            "warning: ingest_external_transcript: transcript truncated at \
             {TRANSCRIPT_INGEST_LINE_LIMIT} lines / {TRANSCRIPT_INGEST_BYTE_LIMIT} bytes \
             ({count} chunks indexed)"
        );
    }

    // Mark as indexed regardless of how many chunks were extracted (including zero,
    // which means the file was present but had no parseable text).
    conn.execute(
        "UPDATE sessions SET transcript_indexed_at = ?2 WHERE id = ?1",
        params![session_id, now],
    )
    .with_context(|| format!("failed to set transcript_indexed_at for session {session_id}"))?;

    Ok(count)
}

/// Extract human-readable text strings from a single transcript JSONL line.
///
/// Targets the coven-code `TranscriptEntry` shape:
/// ```json
/// {"type":"user","message":{"content":[{"type":"text","text":"hello"}]}}
/// ```
/// Also handles a simpler top-level `"text": "..."` field as a fallback.
pub(super) fn extract_transcript_texts(value: &serde_json::Value) -> Vec<String> {
    let mut out = Vec::new();

    // Heuristic 1: message.content array of {type:"text", text:"..."} blocks.
    if let Some(content) = value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_array())
    {
        for block in content {
            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty() {
                        out.push(trimmed);
                    }
                }
            }
        }
    }

    // Heuristic 2: top-level "text" string (simpler/older shapes).
    if out.is_empty() {
        if let Some(text) = value.get("text").and_then(|t| t.as_str()) {
            let trimmed = text.trim().to_string();
            if !trimmed.is_empty() {
                out.push(trimmed);
            }
        }
    }

    out
}
