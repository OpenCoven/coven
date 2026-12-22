use super::*;

pub fn vacuum_store_path(path: &Path) -> Result<StoreVacuumReport> {
    let conn = open_store(path)?;
    let pre_compaction = load_warded_surface_commitments(&conn)?;
    let mut audit_reservation = if pre_compaction.is_empty() {
        None
    } else {
        let variable_payload_bytes =
            pre_compaction.iter().try_fold(0_u64, |total, commitment| {
                let row_bytes = commitment
                    .familiar_id
                    .len()
                    .checked_add(commitment.surface.len())
                    .and_then(|bytes| bytes.checked_add(commitment.entry_hash.len()))
                    .context("compaction audit reservation overflowed")?;
                total
                    .checked_add(
                        u64::try_from(row_bytes).context("compaction audit row overflowed")?,
                    )
                    .context("compaction audit reservation overflowed")
            })?;
        Some(WardAuditReservation::acquire(
            &conn,
            path,
            format!("vacuum:{}", uuid::Uuid::new_v4()),
            "ward-compaction-ledger",
            ward_audit_reservation_bytes(&conn, pre_compaction.len(), variable_payload_bytes)?,
        )?)
    };
    let pre_audit = (|| -> Result<bool> {
        let event_index_rebuilt = sqlite_object_exists(&conn, "table", "events_fts")?;
        if event_index_rebuilt {
            conn.execute("INSERT INTO events_fts(events_fts) VALUES('rebuild')", [])
                .context("failed to rebuild events_fts")?;
        }
        conn.execute_batch("PRAGMA optimize; VACUUM;")
            .context("failed to vacuum Coven store")?;
        Ok(event_index_rebuilt)
    })();
    let event_index_rebuilt = match pre_audit {
        Ok(event_index_rebuilt) => event_index_rebuilt,
        Err(error) => {
            if let Some(reservation) = audit_reservation.take() {
                reservation
                    .finish()
                    .context("failed to release unused compaction audit reservation")?;
            }
            return Err(error);
        }
    };
    if let Some(reservation) = audit_reservation.as_mut() {
        reservation.preserve_if_unfinished();
    }
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let integrity_check = pragma_integrity_check(&conn)?;
    append_compaction_ledger_events(&conn, &pre_compaction)?;
    if let Some(reservation) = audit_reservation {
        reservation.finish()?;
    }

    Ok(StoreVacuumReport {
        event_index_rebuilt,
        integrity_check,
    })
}

pub(super) fn load_warded_surface_commitments(
    conn: &Connection,
) -> Result<Vec<WardedSurfaceCommitment>> {
    let mut stmt = conn
        .prepare(
            "SELECT familiar_id, surface, entry_hash
             FROM ward_manifest
             ORDER BY familiar_id, surface",
        )
        .context("loading warded surface commitments before compaction")?;
    let rows = stmt.query_map([], |row| {
        Ok(WardedSurfaceCommitment {
            familiar_id: row.get(0)?,
            surface: row.get(1)?,
            entry_hash: row.get(2)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("reading warded surface commitments before compaction")
}

pub(super) fn append_compaction_ledger_events(
    conn: &Connection,
    pre_compaction: &[WardedSurfaceCommitment],
) -> Result<()> {
    if pre_compaction.is_empty() {
        return Ok(());
    }

    let format = time::format_description::well_known::Rfc3339;
    let now = time::OffsetDateTime::now_utc().format(&format)?;
    for pre in pre_compaction {
        let post = load_warded_surface_commitment(conn, &pre.familiar_id, &pre.surface)?;
        let decision = match post.as_deref() {
            Some(bytes) if bytes == pre.entry_hash.as_slice() => "compacted:unchanged",
            Some(_) => "compacted:changed",
            None => "compacted:missing_post",
        };
        let files_touched = serde_json::to_string(&[pre.surface.as_str()])?;
        conn.execute(
            "INSERT INTO ward_audit (
                event_type, proposal_id, familiar_id, ward_version, ward_hash,
                tier, decision, approver, diff_hash, files_touched, channel,
                thread_id, submitted_at, decided_at
            ) VALUES (?1, NULL, ?2, NULL, ?3, NULL, ?4, NULL, ?5, ?6, ?7, NULL, ?8, ?8)",
            params![
                coven_threads_core::AuditEventType::CompactionLedger.tag(),
                pre.familiar_id,
                pre.entry_hash,
                decision,
                post,
                files_touched,
                format!("{:?}", coven_threads_core::Channel::Forced).to_lowercase(),
                now,
            ],
        )
        .with_context(|| {
            format!(
                "appending WARD-C6 compaction ledger for {}:{}",
                pre.familiar_id, pre.surface
            )
        })?;
    }
    Ok(())
}

pub(super) fn load_warded_surface_commitment(
    conn: &Connection,
    familiar_id: &str,
    surface: &str,
) -> Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT entry_hash FROM ward_manifest WHERE familiar_id = ?1 AND surface = ?2",
        params![familiar_id, surface],
        |row| row.get(0),
    )
    .optional()
    .context("loading warded surface commitment after compaction")
}

pub(super) fn sqlite_object_exists(
    conn: &Connection,
    object_type: &str,
    name: &str,
) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM sqlite_master WHERE type = ?1 AND name = ?2
        )",
        params![object_type, name],
        |row| row.get::<_, bool>(0),
    )
    .with_context(|| format!("failed to inspect sqlite object {name}"))
}

pub(super) fn pragma_integrity_check(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare("PRAGMA integrity_check")
        .context("failed to prepare integrity_check")?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .context("failed to run integrity_check")?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read integrity_check")?;
    Ok(rows)
}

pub fn insert_sensitive_artifact(
    conn: &Connection,
    record: &SensitiveArtifactRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO sensitive_artifacts (
            id, session_id, event_id, kind, nonce, ciphertext, created_at, expires_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &record.id,
            &record.session_id,
            &record.event_id,
            &record.kind,
            &record.nonce,
            &record.ciphertext,
            &record.created_at,
            &record.expires_at,
        ],
    )
    .with_context(|| format!("failed to insert sensitive artifact {}", record.id))?;
    Ok(())
}

pub fn get_sensitive_artifact(
    conn: &Connection,
    session_id: &str,
    artifact_id: &str,
) -> Result<Option<SensitiveArtifactRecord>> {
    use rusqlite::OptionalExtension;

    let mut statement = conn
        .prepare_cached(
            "SELECT id, session_id, event_id, kind, nonce, ciphertext, created_at, expires_at
             FROM sensitive_artifacts
             WHERE id = ?1 AND session_id = ?2
             LIMIT 1",
        )
        .context("failed to prepare sensitive artifact lookup")?;
    statement
        .query_row(params![artifact_id, session_id], |row| {
            Ok(SensitiveArtifactRecord {
                id: row.get(0)?,
                session_id: row.get(1)?,
                event_id: row.get(2)?,
                kind: row.get(3)?,
                nonce: row.get(4)?,
                ciphertext: row.get(5)?,
                created_at: row.get(6)?,
                expires_at: row.get(7)?,
            })
        })
        .optional()
        .with_context(|| format!("failed to get sensitive artifact {artifact_id}"))
}

#[cfg(test)]
pub fn count_sensitive_artifacts(conn: &Connection) -> Result<i64> {
    conn.query_row("SELECT COUNT(*) FROM sensitive_artifacts", [], |row| {
        row.get(0)
    })
    .context("failed to count sensitive artifacts")
}

pub fn count_prunable_sensitive_artifacts(
    conn: &Connection,
    now: &str,
    retention_cutoff: &str,
) -> Result<i64> {
    conn.query_row(
        "SELECT COUNT(*) FROM sensitive_artifacts WHERE expires_at < ?1 OR created_at < ?2",
        params![now, retention_cutoff],
        |row| row.get(0),
    )
    .context("failed to count prunable sensitive artifacts")
}

pub fn count_events_older_than(conn: &Connection, cutoff: &str) -> Result<i64> {
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM events AS event
             WHERE event.created_at < ?1
               AND {EVENT_NOT_PINNED_BY_UNRESOLVED_HANDOFF_SQL}"
        ),
        params![cutoff],
        |row| row.get(0),
    )
    .context("failed to count old events")
}

pub fn prune_sensitive_artifacts(
    conn: &Connection,
    now: &str,
    retention_cutoff: &str,
) -> Result<usize> {
    conn.execute(
        "DELETE FROM sensitive_artifacts WHERE expires_at < ?1 OR created_at < ?2",
        params![now, retention_cutoff],
    )
    .context("failed to prune sensitive artifacts")
}

pub fn prune_events_older_than(conn: &Connection, cutoff: &str) -> Result<usize> {
    conn.execute(
        &format!(
            "DELETE FROM events AS event
             WHERE event.created_at < ?1
               AND {EVENT_NOT_PINNED_BY_UNRESOLVED_HANDOFF_SQL}"
        ),
        params![cutoff],
    )
    .context("failed to prune events")
}

/// Delete at most one maintenance batch of expired events in a single
/// transaction. The FTS external-content delete trigger runs in that same
/// transaction, so a crash or interrupted process leaves both tables at the
/// previous committed state instead of exposing a half-pruned index.
pub fn prune_events_older_than_bounded(
    conn: &Connection,
    cutoff: &str,
    limit: i64,
) -> Result<usize> {
    let tx = conn
        .unchecked_transaction()
        .context("failed to start bounded event-prune transaction")?;
    let pruned = tx
        .execute(
            &format!(
                "DELETE FROM events AS event
                 WHERE event.rowid IN (
                    SELECT event.rowid FROM events AS event
                    WHERE event.created_at < ?1
                      AND {EVENT_NOT_PINNED_BY_UNRESOLVED_HANDOFF_SQL}
                    ORDER BY event.created_at, event.rowid
                    LIMIT ?2
                 )"
            ),
            params![cutoff, limit.max(1)],
        )
        .context("failed to prune bounded event batch")?;
    tx.commit()
        .context("failed to commit bounded event-prune transaction")?;
    Ok(pruned)
}

pub(super) fn prune_sensitive_artifacts_bounded(
    conn: &Connection,
    now: &str,
    retention_cutoff: &str,
    limit: i64,
) -> Result<usize> {
    let limit = limit.max(1);
    let tx = conn
        .unchecked_transaction()
        .context("failed to start bounded artifact-prune transaction")?;
    let expired_pruned = tx
        .execute(
            BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_EXPIRY_SQL,
            params![now, limit],
        )
        .context("failed to prune bounded expired sensitive-artifact batch")?;
    let remaining_capacity = limit.saturating_sub(
        i64::try_from(expired_pruned).context("bounded artifact prune deleted too many rows")?,
    );
    let aged_pruned = if remaining_capacity > 0 {
        tx.execute(
            BOUNDED_PRUNE_SENSITIVE_ARTIFACTS_BY_CREATED_AT_SQL,
            params![retention_cutoff, remaining_capacity],
        )
        .context("failed to prune bounded aged sensitive-artifact batch")?
    } else {
        0
    };
    tx.commit()
        .context("failed to commit bounded artifact-prune transaction")?;
    expired_pruned
        .checked_add(aged_pruned)
        .context("bounded sensitive-artifact prune overflowed")
}

/// Run the daemon's bounded retention tick. It deliberately never invokes
/// `VACUUM`: compaction remains an explicit operator action because it can
/// monopolize the database and violate session-launch latency expectations.
pub fn run_scheduled_maintenance(
    coven_home: &Path,
    now: &str,
) -> Result<ScheduledMaintenanceReport> {
    let free_disk_bytes = fs2::available_space(coven_home)
        .with_context(|| format!("failed to inspect free disk for {}", coven_home.display()))?;
    run_scheduled_maintenance_with_free_disk(coven_home, now, free_disk_bytes)
}

pub(super) fn run_scheduled_maintenance_with_free_disk(
    coven_home: &Path,
    now: &str,
    free_disk_bytes: u64,
) -> Result<ScheduledMaintenanceReport> {
    if free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES {
        return Ok(ScheduledMaintenanceReport {
            raw_artifacts_pruned: 0,
            events_pruned: 0,
            checkpoint_ran: false,
            blocked_by_free_disk: true,
        });
    }

    let config = privacy::load_with_settings(coven_home, crate::settings::cached())
        .context("failed to load privacy settings for scheduled maintenance")?;
    run_scheduled_maintenance_with_config_and_free_disk(coven_home, now, free_disk_bytes, &config)
}

pub(super) fn run_scheduled_maintenance_with_config_and_free_disk(
    coven_home: &Path,
    now: &str,
    free_disk_bytes: u64,
    config: &PrivacyConfig,
) -> Result<ScheduledMaintenanceReport> {
    if free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES {
        // Do not record this in SQLite: opening a write transaction here would
        // add WAL pressure precisely when the watermark is meant to prevent it.
        // `storage_health` derives the blocked state from free disk directly.
        return Ok(ScheduledMaintenanceReport {
            raw_artifacts_pruned: 0,
            events_pruned: 0,
            checkpoint_ran: false,
            blocked_by_free_disk: true,
        });
    }

    let raw_cutoff = retention_cutoff(now, config.raw_artifact_retention_days.max(1))?;
    let event_cutoff = retention_cutoff(now, config.log_retention_days.max(1))?;
    let store_path = coven_home.join("coven.sqlite3");
    let conn = open_store(&store_path)?;
    let mut raw_artifacts_pruned = 0usize;
    let mut events_pruned = 0usize;

    for _ in 0..MAINTENANCE_MAX_BATCHES_PER_TICK {
        let raw_batch = prune_sensitive_artifacts_bounded(
            &conn,
            now,
            &raw_cutoff,
            MAINTENANCE_ARTIFACT_BATCH_SIZE,
        )?;
        let event_batch =
            prune_events_older_than_bounded(&conn, &event_cutoff, MAINTENANCE_EVENT_BATCH_SIZE)?;

        raw_artifacts_pruned += raw_batch;
        events_pruned += event_batch;

        // Convergence loop keeps startup backlog from stalling one minute behind
        // while still enforcing a predictable per-tick upper bound.
        // The prune helpers report rows deleted as `usize`; the batch bounds are
        // `i64` because they are bound directly to SQL `LIMIT`. Compare in `i64`
        // rather than widening the constants, so the value handed to SQLite and
        // the value compared here stay the same type.
        if (raw_batch as i64) < MAINTENANCE_ARTIFACT_BATCH_SIZE
            && (event_batch as i64) < MAINTENANCE_EVENT_BATCH_SIZE
        {
            break;
        }
    }

    // Record a successful pass even when nothing was expired. Operators need
    // the age of the maintenance loop itself, not merely the most recent row
    // deletion, to tell a healthy empty ledger from a stalled scheduler.
    set_store_meta(&conn, MAINTENANCE_LAST_PRUNE_KEY, now)?;

    let wal_bytes = file_size(&wal_path(&store_path));
    let checkpoint_ran = if wal_bytes >= MAINTENANCE_CHECKPOINT_WAL_BYTES {
        // PASSIVE does as much as it can without waiting on a reader or writer.
        // A blocked checkpoint is still harmless; the WAL size remains visible
        // through `StorageHealth` for an operator to investigate.
        let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        set_store_meta(&conn, MAINTENANCE_LAST_CHECKPOINT_KEY, now)?;
        true
    } else {
        false
    };
    set_store_meta(&conn, MAINTENANCE_LAST_ERROR_KEY, "")?;

    Ok(ScheduledMaintenanceReport {
        raw_artifacts_pruned,
        events_pruned,
        checkpoint_ran,
        blocked_by_free_disk: false,
    })
}

/// Gather storage pressure without mutating the database. Health callers use
/// this after daemon startup has initialized the schema.
#[cfg(test)]
pub fn storage_health(
    coven_home: &Path,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<StorageHealth> {
    let free_disk_bytes = fs2::available_space(coven_home)
        .with_context(|| format!("failed to inspect free disk for {}", coven_home.display()))?;
    Ok(storage_health_with_free_disk_or_unavailable(
        coven_home,
        free_disk_bytes,
        event_writer,
    ))
}

pub fn cached_storage_health(
    coven_home: &Path,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<StorageHealth> {
    let free_disk_bytes = fs2::available_space(coven_home)
        .with_context(|| format!("failed to inspect free disk for {}", coven_home.display()))?;
    cached_storage_health_with_free_disk(coven_home, free_disk_bytes, event_writer)
}

pub(crate) fn cached_storage_health_with_free_disk(
    coven_home: &Path,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<StorageHealth> {
    let snapshot = storage_health_snapshots()
        .read()
        .map_err(|_| anyhow::anyhow!("storage health snapshot lock poisoned"))?
        .get(coven_home)
        .cloned()
        .context("storage health snapshot is unavailable")?;
    let mut health = snapshot.health;
    let store_path = coven_home.join("coven.sqlite3");
    health.database_bytes = file_size(&store_path);
    health.wal_bytes = file_size(&wal_path(&store_path));
    health.free_disk_bytes = free_disk_bytes;
    health.maintenance_blocked = health.free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES;
    if event_writer.is_some() {
        (health.writer_backlog_events, health.writer_backlog_bytes) = writer_backlog(event_writer);
    }
    health.prune_age_seconds = maintenance_age_seconds(health.last_prune_at.as_deref());
    health.checkpoint_age_seconds = maintenance_age_seconds(health.last_checkpoint_at.as_deref());
    // Live free-disk state outranks a stale degraded snapshot: a maintenance
    // failure recorded earlier must not mask the store being unwritable now.
    // `last_maintenance_error` is carried over from the snapshot either way, so
    // the degraded reason survives the promotion to critical.
    if health.maintenance_blocked {
        health.status = "critical".to_string();
    } else if snapshot.degraded {
        health.status = "degraded".to_string();
    } else if snapshot.retention_lagging
        || health.free_disk_bytes < MAINTENANCE_WARN_FREE_DISK_BYTES
        || health.wal_bytes >= MAINTENANCE_CHECKPOINT_WAL_BYTES
        || health.last_maintenance_error.is_some()
    {
        health.status = "warning".to_string();
    } else {
        health.status = "ok".to_string();
    }
    Ok(health)
}

pub fn refresh_storage_health_snapshot_from_connection(
    coven_home: &Path,
    conn: &Connection,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<()> {
    let free_disk_bytes = fs2::available_space(coven_home)
        .with_context(|| format!("failed to inspect free disk for {}", coven_home.display()))?;
    refresh_storage_health_snapshot_from_connection_with_free_disk(
        coven_home,
        conn,
        free_disk_bytes,
        event_writer,
    )
}

pub(crate) fn refresh_storage_health_snapshot_from_connection_with_free_disk(
    coven_home: &Path,
    conn: &Connection,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<()> {
    let previous = if free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES {
        storage_health_snapshots()
            .read()
            .map_err(|_| anyhow::anyhow!("storage health snapshot lock poisoned"))?
            .get(coven_home)
            .cloned()
    } else {
        None
    };
    let mut snapshot =
        storage_health_snapshot_from_connection(coven_home, conn, free_disk_bytes, event_writer)?;
    if let Some(previous) = previous {
        let database_bytes = snapshot.health.database_bytes;
        let wal_bytes = snapshot.health.wal_bytes;
        snapshot = previous;
        snapshot.health.status = "critical".to_string();
        snapshot.health.database_bytes = database_bytes;
        snapshot.health.wal_bytes = wal_bytes;
        snapshot.health.free_disk_bytes = free_disk_bytes;
        snapshot.health.maintenance_blocked = true;
        if event_writer.is_some() {
            (
                snapshot.health.writer_backlog_events,
                snapshot.health.writer_backlog_bytes,
            ) = writer_backlog(event_writer);
        }
    }
    storage_health_snapshots()
        .write()
        .map_err(|_| anyhow::anyhow!("storage health snapshot lock poisoned"))?
        .insert(coven_home.to_path_buf(), snapshot);
    Ok(())
}

pub fn cache_unavailable_storage_health(
    coven_home: &Path,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<()> {
    let known_free_disk_bytes = fs2::available_space(coven_home).ok();
    mark_storage_health_snapshot_degraded(
        coven_home,
        known_free_disk_bytes,
        event_writer,
        "storage health unavailable",
    )
}

pub(crate) fn mark_storage_health_snapshot_maintenance_failure(
    coven_home: &Path,
    known_free_disk_bytes: Option<u64>,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<()> {
    mark_storage_health_snapshot_degraded(
        coven_home,
        known_free_disk_bytes,
        event_writer,
        MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE,
    )
}

pub(super) fn mark_storage_health_snapshot_degraded(
    coven_home: &Path,
    known_free_disk_bytes: Option<u64>,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
    prior_snapshot_error: &str,
) -> Result<()> {
    let mut snapshots = storage_health_snapshots()
        .write()
        .map_err(|_| anyhow::anyhow!("storage health snapshot lock poisoned"))?;
    if let Some(snapshot) = snapshots.get_mut(coven_home) {
        snapshot.degraded = true;
        snapshot.health.status = "degraded".to_string();
        snapshot.health.last_maintenance_error = Some(prior_snapshot_error.to_string());
        if let Some(free_disk_bytes) = known_free_disk_bytes {
            snapshot.health.free_disk_bytes = free_disk_bytes;
            snapshot.health.maintenance_blocked = free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES;
        }
        if event_writer.is_some() {
            (
                snapshot.health.writer_backlog_events,
                snapshot.health.writer_backlog_bytes,
            ) = writer_backlog(event_writer);
        }
        return Ok(());
    }

    let health = unavailable_storage_health(
        coven_home,
        "storage health snapshot refresh failed",
        known_free_disk_bytes,
        event_writer,
    );
    snapshots.insert(
        coven_home.to_path_buf(),
        StorageHealthSnapshot {
            health,
            retention_lagging: false,
            degraded: true,
        },
    );
    Ok(())
}

#[cfg(test)]
pub(super) fn storage_health_with_free_disk(
    coven_home: &Path,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<StorageHealth> {
    if free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES {
        let store_path = coven_home.join("coven.sqlite3");
        let (writer_backlog_events, writer_backlog_bytes) = writer_backlog(event_writer);
        return Ok(StorageHealth {
            status: "critical".to_string(),
            database_bytes: file_size(&store_path),
            wal_bytes: file_size(&wal_path(&store_path)),
            oldest_retained_event_at: None,
            last_prune_at: None,
            prune_age_seconds: None,
            last_checkpoint_at: None,
            checkpoint_age_seconds: None,
            writer_backlog_events,
            writer_backlog_bytes,
            free_disk_bytes,
            maintenance_blocked: true,
            last_maintenance_error: None,
        });
    }
    let config = privacy::load_with_settings(coven_home, crate::settings::cached())
        .context("failed to load privacy settings for storage health")?;
    let retention_cutoff =
        retention_cutoff(&UtcTime::now().nanos_z(), config.log_retention_days.max(1))?;
    parse_rfc3339_utc(&retention_cutoff).context("failed to parse calculated retention cutoff")?;
    let store_path = coven_home.join("coven.sqlite3");
    let conn = open_existing_store_read_only(&store_path)?
        .ok_or_else(|| anyhow::anyhow!("Coven store is unavailable"))?;
    Ok(
        storage_health_snapshot_from_connection(coven_home, &conn, free_disk_bytes, event_writer)?
            .health,
    )
}

pub(super) fn storage_health_snapshot_from_connection(
    coven_home: &Path,
    conn: &Connection,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> Result<StorageHealthSnapshot> {
    let store_path = coven_home.join("coven.sqlite3");
    let database_bytes = file_size(&store_path);
    let wal_bytes = file_size(&wal_path(&store_path));
    let maintenance_blocked = free_disk_bytes < MAINTENANCE_MIN_FREE_DISK_BYTES;
    let (writer_backlog_events, writer_backlog_bytes) = writer_backlog(event_writer);
    if maintenance_blocked {
        return Ok(StorageHealthSnapshot {
            health: StorageHealth {
                status: "critical".to_string(),
                database_bytes,
                wal_bytes,
                oldest_retained_event_at: None,
                last_prune_at: None,
                prune_age_seconds: None,
                last_checkpoint_at: None,
                checkpoint_age_seconds: None,
                writer_backlog_events,
                writer_backlog_bytes,
                free_disk_bytes,
                maintenance_blocked: true,
                last_maintenance_error: None,
            },
            retention_lagging: false,
            degraded: false,
        });
    }

    let config = privacy::load_with_settings(coven_home, crate::settings::cached())
        .context("failed to load privacy settings for storage health")?;
    let retention_cutoff =
        retention_cutoff(&UtcTime::now().nanos_z(), config.log_retention_days.max(1))?;
    let retention_cutoff = parse_rfc3339_utc(&retention_cutoff)
        .context("failed to parse calculated retention cutoff")?;
    // `MIN(created_at)` is NULL on an empty ledger, so the column type has to be
    // stated: `row.get` cannot infer `Option<String>` from the comparison below.
    let oldest_retained_event_at: Option<String> = conn
        .query_row("SELECT MIN(created_at) FROM events", [], |row| row.get(0))
        .context("failed to read oldest retained event")?;
    let retention_lagging = oldest_retained_event_at
        .as_deref()
        .and_then(parse_rfc3339_utc)
        .is_some_and(|oldest_at| oldest_at < retention_cutoff);
    let last_prune_at = get_store_meta(conn, MAINTENANCE_LAST_PRUNE_KEY)?;
    let last_checkpoint_at = get_store_meta(conn, MAINTENANCE_LAST_CHECKPOINT_KEY)?;
    let last_maintenance_error =
        public_maintenance_error(get_store_meta(conn, MAINTENANCE_LAST_ERROR_KEY)?);
    let status = if maintenance_blocked {
        "critical"
    } else if retention_lagging
        || free_disk_bytes < MAINTENANCE_WARN_FREE_DISK_BYTES
        || wal_bytes >= MAINTENANCE_CHECKPOINT_WAL_BYTES
        || last_maintenance_error.is_some()
    {
        "warning"
    } else {
        "ok"
    };

    Ok(StorageHealthSnapshot {
        health: StorageHealth {
            status: status.to_string(),
            database_bytes,
            wal_bytes,
            oldest_retained_event_at,
            prune_age_seconds: maintenance_age_seconds(last_prune_at.as_deref()),
            last_prune_at,
            checkpoint_age_seconds: maintenance_age_seconds(last_checkpoint_at.as_deref()),
            last_checkpoint_at,
            writer_backlog_events,
            writer_backlog_bytes,
            free_disk_bytes,
            maintenance_blocked,
            last_maintenance_error,
        },
        retention_lagging,
        degraded: false,
    })
}

#[cfg(test)]
pub(super) fn storage_health_with_free_disk_or_unavailable(
    coven_home: &Path,
    free_disk_bytes: u64,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> StorageHealth {
    storage_health_with_free_disk(coven_home, free_disk_bytes, event_writer).unwrap_or_else(
        |error| unavailable_storage_health(coven_home, error, Some(free_disk_bytes), event_writer),
    )
}

pub fn unavailable_storage_health(
    coven_home: &Path,
    _error: impl ToString,
    known_free_disk_bytes: Option<u64>,
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> StorageHealth {
    let store_path = coven_home.join("coven.sqlite3");
    let (writer_backlog_events, writer_backlog_bytes) = writer_backlog(event_writer);
    StorageHealth {
        status: "degraded".to_string(),
        database_bytes: file_size(&store_path),
        wal_bytes: file_size(&wal_path(&store_path)),
        oldest_retained_event_at: None,
        last_prune_at: None,
        prune_age_seconds: None,
        last_checkpoint_at: None,
        checkpoint_age_seconds: None,
        writer_backlog_events,
        writer_backlog_bytes,
        free_disk_bytes: known_free_disk_bytes.unwrap_or(0),
        maintenance_blocked: false,
        // The socket API is a compatibility boundary. Do not turn an I/O
        // failure into a COVEN_HOME path disclosure; detailed diagnostics stay
        // in the local recovery log.
        last_maintenance_error: Some("storage health unavailable".to_string()),
    }
}

pub(super) fn writer_backlog(
    event_writer: Option<&crate::event_writer::EventWriterHealth>,
) -> (u64, u64) {
    event_writer
        .map(|health| (health.queued_events as u64, health.queued_bytes as u64))
        .unwrap_or_default()
}

pub fn record_maintenance_error(coven_home: &Path, _details: impl ToString) {
    if let Ok(Some(conn)) = open_existing_store_writable(&coven_home.join("coven.sqlite3")) {
        let _ = set_store_meta(
            &conn,
            MAINTENANCE_LAST_ERROR_KEY,
            MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE,
        );
    }
}

pub(super) fn public_maintenance_error(value: Option<String>) -> Option<String> {
    value
        .filter(|value| !value.is_empty())
        .map(|_| MAINTENANCE_LAST_ERROR_PUBLIC_MESSAGE.to_string())
}

pub(super) fn maintenance_age_seconds(timestamp: Option<&str>) -> Option<u64> {
    let timestamp = timestamp?;
    let parsed = crate::timestamp::parse_rfc3339(timestamp).ok()?;
    std::time::Duration::try_from(UtcTime::now() - parsed)
        .ok()
        .map(|duration| duration.as_secs())
}

pub(super) fn parse_rfc3339_utc(timestamp: &str) -> Option<UtcTime> {
    crate::timestamp::parse_rfc3339(timestamp).ok()
}

pub(super) fn wal_path(store_path: &Path) -> PathBuf {
    let mut wal_path = store_path.as_os_str().to_os_string();
    wal_path.push("-wal");
    PathBuf::from(wal_path)
}

pub(super) fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

pub(super) fn get_store_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT value FROM store_meta WHERE key = ?1",
        params![key],
        |row| row.get(0),
    )
    .optional()
    .with_context(|| format!("failed to read store metadata key {key}"))
}

pub(super) fn set_store_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO store_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .with_context(|| format!("failed to update store metadata key {key}"))?;
    Ok(())
}

pub(super) fn retention_duration(days: u64) -> Result<Duration> {
    let days = i64::try_from(days).context("retention days exceed the supported integer range")?;
    let millis = days
        .checked_mul(86_400_000)
        .context("retention days exceed the supported duration range")?;
    Ok(jiff::SignedDuration::from_millis(millis))
}

pub fn retention_cutoff(now: &str, days: u64) -> Result<String> {
    let parsed =
        crate::timestamp::parse_rfc3339(now).context("invalid retention cutoff timestamp")?;
    let cutoff = parsed
        .checked_sub(retention_duration(days)?)
        .context("retention cutoff timestamp exceeds the supported date range")?;
    Ok(cutoff.nanos_z())
}

pub(super) fn retention_expires_at(created_at: &str, days: u64) -> Result<String> {
    let parsed = crate::timestamp::parse_rfc3339(created_at)
        .context("invalid retention expiry timestamp")?;
    let expires_at = parsed
        .checked_add(retention_duration(days)?)
        .context("retention expiry timestamp exceeds the supported date range")?;
    Ok(expires_at.nanos_z())
}

pub fn artifact_payload(record: &SensitiveArtifactRecord) -> EncryptedPayload {
    EncryptedPayload {
        nonce: record.nonce.clone(),
        ciphertext: record.ciphertext.clone(),
    }
}
