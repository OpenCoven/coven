use super::*;

#[cfg(test)]
pub(super) fn list_session_events(
    coven_home: &Path,
    session_id: &str,
    query: &str,
) -> Result<ApiResponse> {
    list_session_events_with_pool(coven_home, session_id, query, None)
}

pub(super) fn list_session_events_with_pool(
    coven_home: &Path,
    session_id: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let after_seq = match query_param(query, "afterSeq") {
        Some(v) => match v.parse::<i64>() {
            Ok(n) => Some(n),
            Err(_) => {
                return api_error(
                    400,
                    "invalid_request",
                    "afterSeq must be an integer.",
                    Some(json!({ "afterSeq": v })),
                );
            }
        },
        None => None,
    };
    let after_event_id = query_param(query, "afterEventId").map(str::to_string);
    let limit = match query_param(query, "limit") {
        Some(v) => match v.parse::<i64>() {
            Ok(n) => Some(n.clamp(1, MAX_EVENTS_LIMIT)),
            Err(_) => {
                return api_error(
                    400,
                    "invalid_request",
                    "limit must be an integer.",
                    Some(json!({ "limit": v })),
                );
            }
        },
        None => None,
    };
    let requested_limit = limit
        .map(|limit| usize::try_from(limit).context("validated events limit was not representable"))
        .transpose()?;
    let opts = store::EventsQueryOptions {
        after_seq,
        after_event_id,
        limit: None,
    };

    let execute_page = |conn: &mut rusqlite::Connection,
                        turn: Option<parking_lot::FairMutexGuard<'static, ()>>|
     -> Result<ApiResponse> {
        if store::get_session(conn, session_id)?.is_none() {
            return api_error(
                404,
                "session_not_found",
                "Session was not found.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        drop(turn);
        let transaction = conn
            .transaction()
            .context("failed to start bounded event page read")?;
        let initial_after_rowid =
            store::resolve_event_after_rowid(&transaction, session_id, &opts)?;
        let (response, _) = bounded_events_response_from_source(
            requested_limit,
            initial_after_rowid,
            |after_rowid, candidate_limit| {
                store::list_event_candidates(&transaction, session_id, after_rowid, candidate_limit)
            },
            |seq| store::get_event_by_seq(&transaction, session_id, seq),
        )?;
        transaction
            .commit()
            .context("failed to finish bounded event page read")?;
        Ok(response)
    };

    if let Some(pool) = pool {
        return pool.with_read_connection(&store_path(coven_home), |conn| execute_page(conn, None));
    }

    // SQLite loads the schema on the first lookup. When many launches poll
    // together without a warm daemon pool, competing cold readers can delay
    // both that lookup and the event writer. Take turns only through the first
    // query, never across the page transaction. If an opener stalls, fall back
    // to independent reads after a bounded wait.
    static READER_START: parking_lot::FairMutex<()> = parking_lot::FairMutex::new(());
    let turn = READER_START.try_lock_for(std::time::Duration::from_millis(500));
    let mut conn = store::open_event_page(&store_path(coven_home))?;
    execute_page(&mut conn, turn)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct BoundedEventsResponseStats {
    pub(super) candidate_batches: usize,
    pub(super) candidates_examined: usize,
    pub(super) events_loaded: usize,
    pub(super) peak_candidate_batch: usize,
    pub(super) peak_loaded_event_bytes: usize,
}

pub(super) fn bounded_events_response_from_source<FCandidates, FLoad>(
    requested_limit: Option<usize>,
    initial_after_rowid: Option<i64>,
    mut candidates_after: FCandidates,
    mut load_event: FLoad,
) -> Result<(ApiResponse, BoundedEventsResponseStats)>
where
    FCandidates: FnMut(Option<i64>, usize) -> Result<store::EventCandidatePage>,
    FLoad: FnMut(i64) -> Result<Option<store::EventRecord>>,
{
    const EVENTS_PREFIX: &str = r#"{"events":["#;

    let max_body_bytes = coven_client::MAX_RESPONSE_BODY_BYTES.saturating_sub(1);
    let mut stats = BoundedEventsResponseStats::default();
    let mut events_json = String::new();
    let mut accepted = 0_usize;
    let mut scan_after = initial_after_rowid;
    let mut last_seq = None;
    let mut has_more = false;

    'candidate_pages: loop {
        let candidate_limit = requested_limit
            .map(|limit| limit.saturating_sub(accepted).saturating_add(1))
            .unwrap_or(EVENT_CANDIDATE_BATCH_LIMIT)
            .clamp(1, EVENT_CANDIDATE_BATCH_LIMIT);
        let page = candidates_after(scan_after, candidate_limit)?;
        stats.candidate_batches = stats.candidate_batches.saturating_add(1);
        stats.peak_candidate_batch = stats.peak_candidate_batch.max(page.candidates.len());
        if page.candidates.is_empty() {
            break;
        }
        let source_exhausted = page.candidates.len() < candidate_limit;

        for candidate in page.candidates {
            stats.candidates_examined = stats.candidates_examined.saturating_add(1);
            if requested_limit.is_some_and(|limit| accepted >= limit) {
                has_more = true;
                break 'candidate_pages;
            }
            if candidate.allocation_bytes > MAX_EVENT_CANDIDATE_BYTES {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }

            let separator_bytes = usize::from(accepted > 0);
            let fixed_bytes = EVENTS_PREFIX
                .len()
                .saturating_add(events_json.len())
                .saturating_add(separator_bytes)
                .saturating_add(events_response_tail(Some(candidate.seq), false).len());
            let event_json_budget = max_body_bytes.saturating_sub(fixed_bytes);
            if candidate
                .encoded_lower_bound_bytes
                .is_some_and(|lower_bound| lower_bound > event_json_budget)
            {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }

            let event = load_event(candidate.seq)?.with_context(|| {
                format!(
                    "event {} disappeared from the bounded event read snapshot",
                    candidate.seq
                )
            })?;
            let loaded_bytes = event_record_allocation_bytes(&event)?;
            stats.events_loaded = stats.events_loaded.saturating_add(1);
            stats.peak_loaded_event_bytes = stats.peak_loaded_event_bytes.max(loaded_bytes);
            if loaded_bytes > MAX_EVENT_CANDIDATE_BYTES {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            }
            let Some(encoded_event) = serialize_event_with_limit(&event, event_json_budget)? else {
                if accepted == 0 || requested_limit.is_none() {
                    return Ok((oversized_event_response(&candidate)?, stats));
                }
                has_more = true;
                break 'candidate_pages;
            };
            if accepted > 0 {
                events_json.push(',');
            }
            events_json.push_str(&encoded_event);
            accepted += 1;
            last_seq = Some(candidate.seq);
            scan_after = Some(candidate.seq);
        }

        if source_exhausted {
            break;
        }
    }

    let mut body = String::with_capacity(
        EVENTS_PREFIX.len() + events_json.len() + events_response_tail(last_seq, has_more).len(),
    );
    body.push_str(EVENTS_PREFIX);
    body.push_str(&events_json);
    body.push_str(&events_response_tail(last_seq, has_more));
    debug_assert!(body.len() < coven_client::MAX_RESPONSE_BODY_BYTES);
    Ok((ApiResponse::json_body(200, body), stats))
}

pub(super) fn events_response_tail(last_seq: Option<i64>, has_more: bool) -> String {
    match last_seq {
        Some(seq) => format!(r#"],"nextCursor":{{"afterSeq":{seq}}},"hasMore":{has_more}}}"#),
        None => format!(r#"],"nextCursor":null,"hasMore":{has_more}}}"#),
    }
}

pub(super) fn event_record_allocation_bytes(event: &store::EventRecord) -> Result<usize> {
    [
        event.id.len(),
        event.session_id.len(),
        event.kind.len(),
        event.payload_json.len(),
        event.created_at.len(),
    ]
    .into_iter()
    .try_fold(0_usize, |total, field| {
        total
            .checked_add(field)
            .context("loaded event allocation size overflowed")
    })
}

pub(super) struct LimitedJsonWriter {
    pub(super) bytes: Vec<u8>,
    pub(super) limit: usize,
    pub(super) exceeded: bool,
}

impl LimitedJsonWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(64 * 1024)),
            limit,
            exceeded: false,
        }
    }
}

impl Write for LimitedJsonWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "event exceeded encoded response budget",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serialize_event_with_limit(
    event: &store::EventRecord,
    limit: usize,
) -> Result<Option<String>> {
    let mut writer = LimitedJsonWriter::new(limit);
    if let Err(error) = serde_json::to_writer(&mut writer, event) {
        if writer.exceeded {
            return Ok(None);
        }
        return Err(error).context("failed to serialize events API response");
    }
    String::from_utf8(writer.bytes)
        .map(Some)
        .context("serialized event response was not UTF-8")
}

pub(super) fn oversized_event_response(candidate: &store::EventCandidate) -> Result<ApiResponse> {
    let details = match candidate.event_id.as_deref() {
        Some(event_id) => json!({ "eventId": event_id, "seq": candidate.seq }),
        None => json!({ "seq": candidate.seq }),
    };
    api_error(
        413,
        "event_response_too_large",
        "The next event is too large for the daemon transport response limit.",
        Some(details),
    )
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct LogLineDto {
    pub(super) ts: String,
    pub(super) level: &'static str,
    pub(super) message: String,
}

pub(super) fn list_session_log(
    coven_home: &Path,
    session_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let events = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        let opts = store::EventsQueryOptions::default();
        Ok(Some(store::list_events_with_options(
            conn, session_id, &opts,
        )?))
    })?;
    let Some(events) = events else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    let lines: Vec<LogLineDto> = events.into_iter().map(event_to_log_line).collect();
    json_response(200, &lines)
}

pub(super) fn get_session_artifact(
    coven_home: &Path,
    path: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let Some(rest) = path.strip_prefix("/sessions/") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let Some((session_id, artifact_id)) = rest.split_once("/artifacts/") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    if query_param(query, "raw") != Some("1") {
        return api_error(
            400,
            "raw_artifact_requires_raw_flag",
            "Raw artifact retrieval requires raw=1.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }
    let config = privacy::load_config(coven_home).unwrap_or_default();
    if !config.persist_raw_artifacts {
        return api_error(
            403,
            "raw_artifacts_disabled",
            "Raw artifact persistence is not enabled.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }

    let lookup = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store::get_sensitive_artifact(
            conn,
            session_id,
            artifact_id,
        )?))
    })?;
    let Some(maybe_artifact) = lookup else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    let Some(artifact) = maybe_artifact else {
        return api_error(
            404,
            "artifact_not_found",
            "Sensitive artifact was not found.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    };
    if artifact.expires_at <= current_timestamp() {
        return api_error(
            404,
            "artifact_expired",
            "Sensitive artifact has expired.",
            Some(json!({ "sessionId": session_id, "artifactId": artifact_id })),
        );
    }
    let plaintext = SensitiveArtifactStore::load(coven_home)?.decrypt(
        session_id,
        &artifact.event_id,
        &artifact.kind,
        &store::artifact_payload(&artifact),
    )?;
    let payload = serde_json::from_slice::<Value>(&plaintext)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&plaintext).into_owned()));
    json_response(
        200,
        &json!({
            "sessionId": session_id,
            "artifactId": artifact.id,
            "eventId": artifact.event_id,
            "kind": artifact.kind,
            "payload": payload,
        }),
    )
}

pub(super) fn event_to_log_line(event: store::EventRecord) -> LogLineDto {
    let payload: Value = serde_json::from_str(&event.payload_json).unwrap_or(Value::Null);
    let preview = payload_preview(&payload);
    let (level, message) = match event.kind.as_str() {
        "input" => ("info", format!("> {preview}")),
        "output" => ("info", preview),
        "tool_call" => ("tool", preview),
        "error" => ("error", preview),
        other => ("info", format!("{other}: {preview}")),
    };
    LogLineDto {
        ts: event.created_at,
        level,
        message,
    }
}

pub(super) fn payload_preview(payload: &Value) -> String {
    privacy::payload_preview(payload, 240)
}

pub(super) fn insert_event(
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    insert_event_with_adoption(conn, coven_home, session_id, kind, payload, None)
}

pub(super) fn insert_event_with_adoption(
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
    request_adoption_id: Option<&str>,
) -> Result<()> {
    store::insert_event_with_privacy_and_adoption(
        conn,
        coven_home,
        &store::EventRecord {
            // seq is populated by SQLite's rowid on insertion; the 0 here is a
            // placeholder that the INSERT statement ignores.
            seq: 0,
            id: Uuid::new_v4().to_string(),
            session_id: session_id.to_string(),
            kind: kind.to_string(),
            payload_json: serde_json::to_string(&payload)
                .context("failed to serialize event payload")?,
            created_at: current_timestamp(),
        },
        request_adoption_id,
    )
}

pub(super) fn record_direct_session_event(
    runtime: &dyn SessionRuntime,
    conn: &rusqlite::Connection,
    coven_home: &Path,
    session_id: &str,
    kind: &str,
    payload: Value,
) -> Result<()> {
    match runtime.record_session_event(session_id, kind, &payload) {
        Some(result) => result,
        None => insert_event(conn, coven_home, session_id, kind, payload),
    }
}

pub(super) struct DirectSessionEvent<'a> {
    pub(super) session_id: &'a str,
    pub(super) kind: &'a str,
    pub(super) payload: Value,
    pub(super) request_adoption_id: Option<&'a str>,
}

pub(super) fn perform_direct_session_event(
    runtime: &dyn SessionRuntime,
    conn: &rusqlite::Connection,
    coven_home: &Path,
    event: DirectSessionEvent<'_>,
    action: &mut dyn FnMut() -> SessionEventBoundaryResult,
) -> SessionEventBoundaryResult {
    let DirectSessionEvent {
        session_id,
        kind,
        payload,
        request_adoption_id,
    } = event;
    match runtime.with_session_event_boundary(
        session_id,
        kind,
        &payload,
        request_adoption_id,
        action,
    ) {
        Some(result) => result,
        None => {
            action()?;
            insert_event_with_adoption(
                conn,
                coven_home,
                session_id,
                kind,
                payload,
                request_adoption_id,
            )
            .map_err(SessionEventBoundaryError::Persistence)
        }
    }
}
