use super::*;

pub fn insert_event(conn: &Connection, record: &EventRecord) -> Result<()> {
    let compiled = privacy::CompiledPrivacyConfig::default_shared();
    let (redacted_payload, sensitive) = compiled.redact_payload_json_cow(&record.payload_json);
    let redaction_status = if sensitive { "redacted" } else { "clean" };
    insert_event_raw(
        conn,
        record,
        redacted_payload.as_ref(),
        redaction_status,
        sensitive,
        None,
    )
}

pub fn insert_event_with_privacy(
    conn: &Connection,
    coven_home: &Path,
    record: &EventRecord,
) -> Result<()> {
    insert_event_with_privacy_and_adoption(conn, coven_home, record, None)
}

pub fn insert_event_with_privacy_and_adoption(
    conn: &Connection,
    coven_home: &Path,
    record: &EventRecord,
    request_adoption_id: Option<&str>,
) -> Result<()> {
    let compiled = privacy::load_compiled_config(coven_home)
        .unwrap_or_else(|_| privacy::CompiledPrivacyConfig::default_shared());
    insert_event_with_compiled_privacy(conn, coven_home, record, &compiled, request_adoption_id)
}

pub(crate) fn insert_event_with_compiled_privacy(
    conn: &Connection,
    coven_home: &Path,
    record: &EventRecord,
    compiled: &privacy::CompiledPrivacyConfig,
    request_adoption_id: Option<&str>,
) -> Result<()> {
    let (redacted_payload, sensitive) = compiled.redact_payload_json_cow(&record.payload_json);
    let redaction_status = if sensitive { "redacted" } else { "clean" };
    insert_event_raw(
        conn,
        record,
        redacted_payload.as_ref(),
        redaction_status,
        sensitive,
        request_adoption_id,
    )?;

    if compiled.config.persist_raw_artifacts && sensitive {
        persist_sensitive_artifact_for_event(
            conn,
            coven_home,
            &record.id,
            &record.session_id,
            &record.kind,
            &record.created_at,
            record.payload_json.as_bytes(),
            &compiled.config,
        )?;
    }

    Ok(())
}

/// Persist a coalesced `output` event (`{"data": ...}`) without round-tripping
/// the JSON envelope through `serde_json::Value` for privacy redaction.
pub(crate) fn insert_output_event_with_compiled_privacy(
    conn: &Connection,
    coven_home: &Path,
    id: &str,
    session_id: &str,
    data: &str,
    created_at: &str,
    compiled: &privacy::CompiledPrivacyConfig,
) -> Result<()> {
    let redacted_data = compiled.redact_text_cow(data);
    let sensitive = matches!(redacted_data, std::borrow::Cow::Owned(_));
    let payload_json =
        serde_json::to_string(&serde_json::json!({ "data": redacted_data.as_ref() }))
            .context("failed to serialize raw output")?;
    let redaction_status = if sensitive { "redacted" } else { "clean" };
    let record = EventRecord {
        seq: 0,
        id: id.to_string(),
        session_id: session_id.to_string(),
        kind: "output".to_string(),
        payload_json,
        created_at: created_at.to_string(),
    };
    insert_event_raw(
        conn,
        &record,
        &record.payload_json,
        redaction_status,
        sensitive,
        None,
    )?;

    if compiled.config.persist_raw_artifacts && sensitive {
        let raw_payload_json = serde_json::to_string(&serde_json::json!({ "data": data }))
            .context("failed to serialize unredacted raw output")?;
        persist_sensitive_artifact_for_event(
            conn,
            coven_home,
            &record.id,
            &record.session_id,
            &record.kind,
            &record.created_at,
            raw_payload_json.as_bytes(),
            &compiled.config,
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn persist_sensitive_artifact_for_event(
    conn: &Connection,
    coven_home: &Path,
    event_id: &str,
    session_id: &str,
    kind: &str,
    created_at: &str,
    raw_payload_bytes: &[u8],
    config: &PrivacyConfig,
) -> Result<()> {
    let artifact_result =
        retention_expires_at(created_at, config.raw_artifact_retention_days.max(1)).and_then(
            |expires_at| {
                SensitiveArtifactStore::load(coven_home)
                    .and_then(|store| store.encrypt(session_id, event_id, kind, raw_payload_bytes))
                    .and_then(|encrypted| {
                        insert_sensitive_artifact(
                            conn,
                            &SensitiveArtifactRecord {
                                id: event_id.to_string(),
                                session_id: session_id.to_string(),
                                event_id: event_id.to_string(),
                                kind: kind.to_string(),
                                nonce: encrypted.nonce,
                                ciphertext: encrypted.ciphertext,
                                created_at: created_at.to_string(),
                                expires_at,
                            },
                        )
                    })
            },
        );
    let redaction_status = if artifact_result.is_ok() {
        "redacted_raw_encrypted"
    } else {
        "redacted_raw_unavailable"
    };
    set_event_redaction_status(conn, event_id, redaction_status)
}

pub(super) fn insert_event_raw(
    conn: &Connection,
    record: &EventRecord,
    payload_json: &str,
    redaction_status: &str,
    sensitive: bool,
    request_adoption_id: Option<&str>,
) -> Result<()> {
    conn.execute_batch("SAVEPOINT insert_event_raw")
        .context("failed to start event insertion savepoint")?;
    let result = (|| {
        let mut statement = conn
            .prepare_cached(
                "INSERT INTO events (
                    id,
                    session_id,
                    kind,
                    payload_json,
                    created_at,
                    redaction_status,
                    sensitive,
                    request_adoption_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .context("failed to prepare event insert")?;
        statement
            .execute(params![
                &record.id,
                &record.session_id,
                &record.kind,
                payload_json,
                &record.created_at,
                redaction_status,
                if sensitive { 1 } else { 0 },
                request_adoption_id,
            ])
            .with_context(|| format!("failed to insert event {}", record.id))?;
        // Same savepoint as the event: the evidence commits or rolls back with
        // the row it describes, even when the caller has no outer transaction.
        crate::reply_attribution::record_event_attribution(
            conn,
            &record.id,
            &record.session_id,
            &record.kind,
            payload_json,
            &record.created_at,
        )?;
        conn.execute_batch("RELEASE insert_event_raw")
            .context("failed to commit event and attribution")?;
        Ok(())
    })();

    if result.is_err() {
        let _ = conn.execute_batch("ROLLBACK TO insert_event_raw; RELEASE insert_event_raw");
    }
    result
}

pub(super) fn set_event_redaction_status(
    conn: &Connection,
    event_id: &str,
    status: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE events SET redaction_status = ?2 WHERE id = ?1",
        params![event_id, status],
    )
    .with_context(|| format!("failed to update redaction status for event {event_id}"))?;
    Ok(())
}

pub fn insert_json_event(
    conn: &Connection,
    session_id: &str,
    kind: &str,
    payload: &serde_json::Value,
    created_at: &str,
) -> Result<()> {
    let record = EventRecord {
        // seq is populated by SQLite's rowid on insertion; 0 is a placeholder
        // that the INSERT statement ignores.
        seq: 0,
        id: uuid::Uuid::new_v4().to_string(),
        session_id: session_id.to_string(),
        kind: kind.to_string(),
        payload_json: payload.to_string(),
        created_at: created_at.to_string(),
    };
    insert_event(conn, &record)
}

pub fn list_events(conn: &Connection, session_id: &str) -> Result<Vec<EventRecord>> {
    list_events_with_options(conn, session_id, &EventsQueryOptions::default())
}

#[cfg(test)]
pub fn latest_event_seq(conn: &Connection, session_id: &str) -> Result<i64> {
    conn.query_row(
        "SELECT COALESCE(MAX(rowid), 0) FROM events WHERE session_id = ?1",
        [session_id],
        |row| row.get(0),
    )
    .context("failed to read latest event sequence")
}

pub fn event_kind_exists(conn: &Connection, session_id: &str, kind: &str) -> Result<bool> {
    use rusqlite::OptionalExtension;

    let exists = conn
        .query_row(
            "SELECT 1 FROM events WHERE session_id = ?1 AND kind = ?2 LIMIT 1",
            params![session_id, kind],
            |_| Ok(()),
        )
        .optional()
        .context("failed to query event kind existence")?
        .is_some();
    Ok(exists)
}

pub(crate) fn resolve_event_after_rowid(
    conn: &Connection,
    session_id: &str,
    opts: &EventsQueryOptions,
) -> Result<Option<i64>> {
    if let Some(seq) = opts.after_seq {
        return Ok(Some(seq));
    }
    let Some(event_id) = opts.after_event_id.as_ref() else {
        return Ok(None);
    };
    let mut statement = conn
        .prepare_cached("SELECT rowid FROM events WHERE id = ?1 AND session_id = ?2 LIMIT 1")
        .context("failed to prepare event cursor lookup")?;
    statement
        .query_row(params![event_id, session_id], |row| row.get::<_, i64>(0))
        .optional()
        .context("failed to resolve event cursor by event id")
}

pub(crate) fn list_event_candidates(
    conn: &Connection,
    session_id: &str,
    after_rowid: Option<i64>,
    limit: usize,
) -> Result<EventCandidatePage> {
    const ERROR_EVENT_ID_MAX_BYTES: i64 = 512;

    if limit == 0 {
        return Ok(EventCandidatePage {
            candidates: Vec::new(),
        });
    }
    let limit = i64::try_from(limit).context("event candidate limit exceeded SQLite range")?;
    let (sql, params): (&str, Vec<rusqlite::types::Value>) = if let Some(after_rowid) = after_rowid
    {
        (
            "SELECT
                rowid,
                CASE WHEN octet_length(id) <= ?3 THEN id ELSE NULL END,
                octet_length(id),
                octet_length(session_id),
                octet_length(kind),
                octet_length(payload_json),
                octet_length(created_at),
                redaction_status = 'legacy'
             FROM events
             WHERE session_id = ?1 AND rowid > ?2
             ORDER BY rowid ASC
             LIMIT ?4",
            vec![
                session_id.to_owned().into(),
                after_rowid.into(),
                ERROR_EVENT_ID_MAX_BYTES.into(),
                limit.into(),
            ],
        )
    } else {
        (
            "SELECT
                rowid,
                CASE WHEN octet_length(id) <= ?2 THEN id ELSE NULL END,
                octet_length(id),
                octet_length(session_id),
                octet_length(kind),
                octet_length(payload_json),
                octet_length(created_at),
                redaction_status = 'legacy'
             FROM events
             WHERE session_id = ?1
             ORDER BY rowid ASC
             LIMIT ?3",
            vec![
                session_id.to_owned().into(),
                ERROR_EVENT_ID_MAX_BYTES.into(),
                limit.into(),
            ],
        )
    };
    let mut statement = conn
        .prepare_cached(sql)
        .context("failed to prepare bounded event candidate query")?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(params))
        .context("failed to query bounded event candidates")?;
    let mut candidates = Vec::with_capacity(usize::try_from(limit).unwrap_or_default());
    while let Some(row) = rows
        .next()
        .context("failed to read bounded event candidate")?
    {
        let mut allocation_bytes = 0_usize;
        for column in 2..=6 {
            let field_bytes: i64 = row
                .get(column)
                .context("event candidate contained an invalid field length")?;
            let field_bytes = usize::try_from(field_bytes)
                .context("event candidate contained a negative or oversized field length")?;
            allocation_bytes = allocation_bytes
                .checked_add(field_bytes)
                .context("event candidate allocation size overflowed")?;
        }
        let is_legacy_redaction: bool = row
            .get(7)
            .context("event candidate contained an invalid redaction status")?;
        candidates.push(EventCandidate {
            seq: row.get(0).context("event candidate had no sequence")?,
            event_id: row
                .get(1)
                .context("event candidate had an invalid bounded id")?,
            allocation_bytes,
            encoded_lower_bound_bytes: (!is_legacy_redaction).then_some(allocation_bytes),
        });
    }
    Ok(EventCandidatePage { candidates })
}

pub(crate) fn get_event_by_seq(
    conn: &Connection,
    session_id: &str,
    seq: i64,
) -> Result<Option<EventRecord>> {
    let mut statement = conn
        .prepare_cached(
            "SELECT rowid AS seq, id, session_id, kind, payload_json, created_at, redaction_status
             FROM events
             WHERE session_id = ?1 AND rowid = ?2",
        )
        .context("failed to prepare bounded event candidate lookup")?;
    statement
        .query_row(params![session_id, seq], event_record_from_row)
        .optional()
        .context("failed to load bounded event candidate")
}

pub(super) fn event_record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<EventRecord> {
    let mut record = EventRecord {
        seq: row.get(0)?,
        id: row.get(1)?,
        session_id: row.get(2)?,
        kind: row.get(3)?,
        payload_json: row.get(4)?,
        created_at: row.get(5)?,
    };
    let redaction_status: String = row.get(6)?;
    if redaction_status == "legacy" {
        record.payload_json = privacy::redact_payload_json(&record.payload_json);
    }
    Ok(record)
}

pub(super) fn events_list_sql(has_cursor: bool, has_limit: bool) -> String {
    // All user-provided values are bound via parameterized placeholders
    // (?1, ?2, ?3), so there is no SQL injection risk.
    let mut sql = String::from(
        "SELECT rowid AS seq, id, session_id, kind, payload_json, created_at, redaction_status
         FROM events WHERE session_id = ?1",
    );
    if has_cursor {
        sql.push_str(" AND rowid > ?2");
    }
    sql.push_str(" ORDER BY rowid ASC");
    if has_limit {
        let pos = if has_cursor { "?3" } else { "?2" };
        sql.push_str(&format!(" LIMIT {pos}"));
    }
    sql
}

pub fn list_events_with_options(
    conn: &Connection,
    session_id: &str,
    opts: &EventsQueryOptions,
) -> Result<Vec<EventRecord>> {
    let after_rowid = resolve_event_after_rowid(conn, session_id, opts)?;
    let sql = events_list_sql(after_rowid.is_some(), opts.limit.is_some());

    let mut statement = conn
        .prepare_cached(&sql)
        .context("failed to prepare event list query")?;

    let events = match (after_rowid, opts.limit) {
        (Some(after), Some(limit)) => statement
            .query_map(params![session_id, after, limit], event_record_from_row)
            .context("failed to query events")?,
        (Some(after), None) => statement
            .query_map(params![session_id, after], event_record_from_row)
            .context("failed to query events")?,
        (None, Some(limit)) => statement
            .query_map(params![session_id, limit], event_record_from_row)
            .context("failed to query events")?,
        (None, None) => statement
            .query_map(params![session_id], event_record_from_row)
            .context("failed to query events")?,
    }
    .collect::<std::result::Result<Vec<_>, _>>()
    .context("failed to read events")?;

    Ok(events)
}
