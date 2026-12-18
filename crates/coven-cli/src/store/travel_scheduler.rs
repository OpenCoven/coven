use super::*;

pub fn upsert_repository(conn: &Connection, record: &RepositoryRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO repositories (
            id,
            path,
            package_name,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5)
        ON CONFLICT(id) DO UPDATE SET
            path = excluded.path,
            package_name = excluded.package_name,
            updated_at = excluded.updated_at",
        params![
            &record.id,
            &record.path,
            &record.package_name,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert repository {}", record.id))?;

    Ok(())
}

pub fn get_repository(conn: &Connection, id: &str) -> Result<Option<RepositoryRecord>> {
    use rusqlite::OptionalExtension;

    conn.query_row(
        "SELECT id, path, package_name, created_at, updated_at
         FROM repositories
         WHERE id = ?1
         LIMIT 1",
        params![id],
        |row| {
            Ok(RepositoryRecord {
                id: row.get(0)?,
                path: row.get(1)?,
                package_name: row.get(2)?,
                created_at: row.get(3)?,
                updated_at: row.get(4)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to get repository {id}"))
}

pub fn repositories_table_exists(conn: &Connection) -> Result<bool> {
    let exists = conn
        .query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM sqlite_master
                WHERE type = 'table' AND name = 'repositories'
            )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .context("failed to inspect repositories schema")?;

    Ok(exists)
}

pub fn get_or_insert_store_meta(
    conn: &Connection,
    key: &str,
    default_value: &str,
) -> Result<String> {
    let read = || {
        conn.query_row(
            "SELECT value FROM store_meta WHERE key = ?1",
            params![key],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .with_context(|| format!("failed to read store_meta key {key}"))
    };
    // Read first: this runs on every request to bind the store identity, and
    // an unconditional INSERT OR IGNORE takes the write lock each time even
    // when the key already exists.
    if let Some(value) = read()? {
        return Ok(value);
    }
    conn.execute(
        "INSERT OR IGNORE INTO store_meta(key, value) VALUES(?1, ?2)",
        params![key, default_value],
    )
    .with_context(|| format!("failed to initialize store_meta key {key}"))?;
    read()?.with_context(|| format!("store_meta key {key} vanished after initialization"))
}

pub fn insert_travel_profile(conn: &Connection, record: &TravelProfileRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO travel_profiles (
            id,
            familiar_id,
            workspace_id,
            version,
            generated_at,
            expires_at,
            stale_after,
            source_hub_id,
            source_revision_json,
            permissions_json,
            payload_json,
            encoding,
            content_hash,
            profile_blob,
            created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        params![
            &record.id,
            &record.familiar_id,
            &record.workspace_id,
            &record.version,
            &record.generated_at,
            &record.expires_at,
            &record.stale_after,
            &record.source_hub_id,
            &record.source_revision_json,
            &record.permissions_json,
            &record.payload_json,
            &record.encoding,
            &record.content_hash,
            &record.profile_blob,
            &record.created_at,
        ],
    )
    .with_context(|| format!("failed to insert travel profile {}", record.id))?;
    Ok(())
}

pub fn get_travel_profile(conn: &Connection, id: &str) -> Result<Option<TravelProfileRecord>> {
    conn.query_row(
        "SELECT
            id,
            familiar_id,
            workspace_id,
            version,
            generated_at,
            expires_at,
            stale_after,
            source_hub_id,
            source_revision_json,
            permissions_json,
            payload_json,
            encoding,
            content_hash,
            profile_blob,
            created_at
         FROM travel_profiles
         WHERE id = ?1
         LIMIT 1",
        params![id],
        travel_profile_from_row,
    )
    .optional()
    .with_context(|| format!("failed to read travel profile {id}"))
}

pub(super) fn travel_profile_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<TravelProfileRecord> {
    Ok(TravelProfileRecord {
        id: row.get(0)?,
        familiar_id: row.get(1)?,
        workspace_id: row.get(2)?,
        version: row.get(3)?,
        generated_at: row.get(4)?,
        expires_at: row.get(5)?,
        stale_after: row.get(6)?,
        source_hub_id: row.get(7)?,
        source_revision_json: row.get(8)?,
        permissions_json: row.get(9)?,
        payload_json: row.get(10)?,
        encoding: row.get(11)?,
        content_hash: row.get(12)?,
        profile_blob: row.get(13)?,
        created_at: row.get(14)?,
    })
}

pub fn insert_travel_delta(conn: &Connection, record: &TravelDeltaRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO travel_deltas (
            id,
            profile_id,
            source_hub_id,
            client_id,
            state,
            raw_delta_json,
            accepted_events,
            accepted_artifacts,
            memory_review_state,
            canonical_memory_overwrite_applied,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            &record.id,
            &record.profile_id,
            &record.source_hub_id,
            &record.client_id,
            &record.state,
            &record.raw_delta_json,
            record.accepted_events,
            record.accepted_artifacts,
            &record.memory_review_state,
            if record.canonical_memory_overwrite_applied {
                1
            } else {
                0
            },
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to insert travel delta {}", record.id))?;
    Ok(())
}

pub fn latest_travel_delta_for_client(
    conn: &Connection,
    client_id: &str,
) -> Result<Option<TravelDeltaRecord>> {
    conn.query_row(
        "SELECT
            id,
            profile_id,
            source_hub_id,
            client_id,
            state,
            raw_delta_json,
            accepted_events,
            accepted_artifacts,
            memory_review_state,
            canonical_memory_overwrite_applied,
            created_at,
            updated_at
         FROM travel_deltas
         WHERE client_id = ?1
         ORDER BY updated_at DESC, id DESC
         LIMIT 1",
        params![client_id],
        travel_delta_from_row,
    )
    .optional()
    .with_context(|| format!("failed to read latest travel delta for client {client_id}"))
}

pub(super) fn travel_delta_from_row(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<TravelDeltaRecord> {
    let overwrite_applied: i64 = row.get(9)?;
    Ok(TravelDeltaRecord {
        id: row.get(0)?,
        profile_id: row.get(1)?,
        source_hub_id: row.get(2)?,
        client_id: row.get(3)?,
        state: row.get(4)?,
        raw_delta_json: row.get(5)?,
        accepted_events: row.get(6)?,
        accepted_artifacts: row.get(7)?,
        memory_review_state: row.get(8)?,
        canonical_memory_overwrite_applied: overwrite_applied != 0,
        created_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

pub fn insert_scheduler_decision(
    conn: &Connection,
    record: &SchedulerDecisionRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO scheduler_decisions (
            id,
            job_id,
            target_role,
            target_node_id,
            target_json,
            reason,
            inputs_json,
            created_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            &record.id,
            &record.job_id,
            &record.target_role,
            &record.target_node_id,
            &record.target_json,
            &record.reason,
            &record.inputs_json,
            &record.created_at,
        ],
    )
    .with_context(|| format!("failed to insert scheduler decision {}", record.id))?;
    Ok(())
}

pub fn get_scheduler_decision(
    conn: &Connection,
    id: &str,
) -> Result<Option<SchedulerDecisionRecord>> {
    conn.query_row(
        "SELECT
            id,
            job_id,
            target_role,
            target_node_id,
            target_json,
            reason,
            inputs_json,
            created_at
         FROM scheduler_decisions
         WHERE id = ?1
         LIMIT 1",
        params![id],
        |row| {
            Ok(SchedulerDecisionRecord {
                id: row.get(0)?,
                job_id: row.get(1)?,
                target_role: row.get(2)?,
                target_node_id: row.get(3)?,
                target_json: row.get(4)?,
                reason: row.get(5)?,
                inputs_json: row.get(6)?,
                created_at: row.get(7)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read scheduler decision {id}"))
}

pub fn upsert_executor_queue(conn: &Connection, record: &ExecutorQueueRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO executor_queue (
            node_id,
            job_ids_json,
            updated_at
        ) VALUES (?1, ?2, ?3)
        ON CONFLICT(node_id) DO UPDATE SET
            job_ids_json = excluded.job_ids_json,
            updated_at = excluded.updated_at",
        params![&record.node_id, &record.job_ids_json, &record.updated_at],
    )
    .with_context(|| format!("failed to upsert executor queue {}", record.node_id))?;
    Ok(())
}

pub fn get_executor_queue(conn: &Connection, node_id: &str) -> Result<Option<ExecutorQueueRecord>> {
    conn.query_row(
        "SELECT node_id, job_ids_json, updated_at
         FROM executor_queue
         WHERE node_id = ?1
         LIMIT 1",
        params![node_id],
        |row| {
            Ok(ExecutorQueueRecord {
                node_id: row.get(0)?,
                job_ids_json: row.get(1)?,
                updated_at: row.get(2)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read executor queue {node_id}"))
}

pub fn list_executor_queues(conn: &Connection) -> Result<Vec<ExecutorQueueRecord>> {
    let mut statement = conn
        .prepare(
            "SELECT node_id, job_ids_json, updated_at
             FROM executor_queue
             ORDER BY node_id",
        )
        .context("failed to prepare executor queue list")?;
    let rows = statement
        .query_map([], |row| {
            Ok(ExecutorQueueRecord {
                node_id: row.get(0)?,
                job_ids_json: row.get(1)?,
                updated_at: row.get(2)?,
            })
        })
        .context("failed to list executor queues")?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row.context("failed to read executor queue row")?);
    }
    Ok(records)
}

pub fn upsert_node(conn: &Connection, record: &NodeRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO node_registry (
            node_id,
            role,
            transport,
            transport_config_json,
            capabilities_json,
            available,
            queue_pressure,
            last_health_at,
            last_error,
            registered_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
        ON CONFLICT(node_id) DO UPDATE SET
            role = excluded.role,
            transport = excluded.transport,
            transport_config_json = excluded.transport_config_json,
            capabilities_json = excluded.capabilities_json,
            available = excluded.available,
            queue_pressure = excluded.queue_pressure,
            last_health_at = excluded.last_health_at,
            last_error = excluded.last_error,
            updated_at = excluded.updated_at",
        params![
            &record.node_id,
            &record.role,
            &record.transport,
            &record.transport_config_json,
            &record.capabilities_json,
            if record.available { 1 } else { 0 },
            record.queue_pressure,
            &record.last_health_at,
            &record.last_error,
            &record.registered_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert node {}", record.node_id))?;
    Ok(())
}

pub(super) fn node_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<NodeRecord> {
    let available: i64 = row.get(5)?;
    Ok(NodeRecord {
        node_id: row.get(0)?,
        role: row.get(1)?,
        transport: row.get(2)?,
        transport_config_json: row.get(3)?,
        capabilities_json: row.get(4)?,
        available: available != 0,
        queue_pressure: row.get(6)?,
        last_health_at: row.get(7)?,
        last_error: row.get(8)?,
        registered_at: row.get(9)?,
        updated_at: row.get(10)?,
    })
}

pub(super) const NODE_COLUMNS: &str =
    "node_id, role, transport, transport_config_json, capabilities_json, \
     available, queue_pressure, last_health_at, last_error, registered_at, updated_at";

pub fn get_node(conn: &Connection, node_id: &str) -> Result<Option<NodeRecord>> {
    conn.query_row(
        &format!("SELECT {NODE_COLUMNS} FROM node_registry WHERE node_id = ?1 LIMIT 1"),
        params![node_id],
        node_from_row,
    )
    .optional()
    .with_context(|| format!("failed to read node {node_id}"))
}

pub fn list_nodes(conn: &Connection) -> Result<Vec<NodeRecord>> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {NODE_COLUMNS} FROM node_registry ORDER BY node_id"
        ))
        .context("failed to prepare node registry list")?;
    let rows = statement
        .query_map([], node_from_row)
        .context("failed to list node registry")?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row.context("failed to read node registry row")?);
    }
    Ok(records)
}

pub fn upsert_executor_dispatch(conn: &Connection, record: &ExecutorDispatchRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO executor_dispatches (
            job_id,
            node_id,
            status,
            job_json,
            envelope_json,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
        ON CONFLICT(job_id) DO UPDATE SET
            node_id = excluded.node_id,
            status = excluded.status,
            job_json = excluded.job_json,
            envelope_json = excluded.envelope_json,
            updated_at = excluded.updated_at",
        params![
            &record.job_id,
            &record.node_id,
            &record.status,
            &record.job_json,
            &record.envelope_json,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert executor dispatch {}", record.job_id))?;
    Ok(())
}

pub fn insert_executor_dispatch_if_absent(
    conn: &Connection,
    record: &ExecutorDispatchRecord,
) -> Result<bool> {
    let affected = conn
        .execute(
            "INSERT INTO executor_dispatches (
                job_id,
                node_id,
                status,
                job_json,
                envelope_json,
                created_at,
                updated_at
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
            ON CONFLICT(job_id) DO NOTHING",
            params![
                &record.job_id,
                &record.node_id,
                &record.status,
                &record.job_json,
                &record.envelope_json,
                &record.created_at,
                &record.updated_at,
            ],
        )
        .with_context(|| format!("failed to insert executor dispatch {}", record.job_id))?;
    Ok(affected == 1)
}

pub fn get_executor_dispatch(
    conn: &Connection,
    job_id: &str,
) -> Result<Option<ExecutorDispatchRecord>> {
    conn.query_row(
        "SELECT job_id, node_id, status, job_json, envelope_json, created_at, updated_at
         FROM executor_dispatches
         WHERE job_id = ?1
         LIMIT 1",
        params![job_id],
        |row| {
            Ok(ExecutorDispatchRecord {
                job_id: row.get(0)?,
                node_id: row.get(1)?,
                status: row.get(2)?,
                job_json: row.get(3)?,
                envelope_json: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read executor dispatch {job_id}"))
}

pub fn append_executor_result_envelope(
    conn: &Connection,
    record: &ExecutorResultEnvelopeRecord,
) -> Result<bool> {
    let affected = conn
        .execute(
            "INSERT INTO executor_result_envelopes (
                envelope_id,
                job_id,
                node_id,
                envelope_json,
                recorded_at
            ) VALUES (?1, ?2, ?3, ?4, ?5)
            ON CONFLICT(envelope_id) DO NOTHING",
            params![
                &record.envelope_id,
                &record.job_id,
                &record.node_id,
                &record.envelope_json,
                &record.recorded_at,
            ],
        )
        .with_context(|| {
            format!(
                "failed to append executor result envelope {}",
                record.envelope_id
            )
        })?;
    Ok(affected == 1)
}

pub fn list_executor_result_envelopes(
    conn: &Connection,
    job_id: &str,
) -> Result<Vec<ExecutorResultEnvelopeRecord>> {
    let mut statement = conn
        .prepare(
            "SELECT envelope_id, job_id, node_id, envelope_json, recorded_at
             FROM executor_result_envelopes
             WHERE job_id = ?1
             ORDER BY sequence",
        )
        .with_context(|| format!("failed to prepare executor result envelope list {job_id}"))?;
    let rows = statement
        .query_map(params![job_id], |row| {
            Ok(ExecutorResultEnvelopeRecord {
                envelope_id: row.get(0)?,
                job_id: row.get(1)?,
                node_id: row.get(2)?,
                envelope_json: row.get(3)?,
                recorded_at: row.get(4)?,
            })
        })
        .with_context(|| format!("failed to list executor result envelopes {job_id}"))?;
    let mut records = Vec::new();
    for row in rows {
        records.push(
            row.with_context(|| format!("failed to read executor result envelope {job_id}"))?,
        );
    }
    Ok(records)
}

pub fn upsert_hub_job(conn: &Connection, record: &HubJobRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO hub_jobs (
            job_id,
            state,
            priority,
            required_capabilities_json,
            assigned_node_id,
            loop_id,
            payload_json,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
        ON CONFLICT(job_id) DO UPDATE SET
            state = excluded.state,
            priority = excluded.priority,
            required_capabilities_json = excluded.required_capabilities_json,
            assigned_node_id = excluded.assigned_node_id,
            loop_id = excluded.loop_id,
            payload_json = excluded.payload_json,
            updated_at = excluded.updated_at",
        params![
            &record.job_id,
            &record.state,
            record.priority,
            &record.required_capabilities_json,
            &record.assigned_node_id,
            &record.loop_id,
            &record.payload_json,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert hub job {}", record.job_id))?;
    Ok(())
}

pub(super) fn hub_job_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<HubJobRecord> {
    Ok(HubJobRecord {
        job_id: row.get(0)?,
        state: row.get(1)?,
        priority: row.get(2)?,
        required_capabilities_json: row.get(3)?,
        assigned_node_id: row.get(4)?,
        loop_id: row.get(5)?,
        payload_json: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

pub(super) const HUB_JOB_COLUMNS: &str = "job_id, state, priority, required_capabilities_json, \
     assigned_node_id, loop_id, payload_json, created_at, updated_at";

pub fn get_hub_job(conn: &Connection, job_id: &str) -> Result<Option<HubJobRecord>> {
    conn.query_row(
        &format!("SELECT {HUB_JOB_COLUMNS} FROM hub_jobs WHERE job_id = ?1 LIMIT 1"),
        params![job_id],
        hub_job_from_row,
    )
    .optional()
    .with_context(|| format!("failed to read hub job {job_id}"))
}

pub fn list_hub_jobs(conn: &Connection, state: Option<&str>) -> Result<Vec<HubJobRecord>> {
    let mut records = Vec::new();
    match state {
        Some(state) => {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT {HUB_JOB_COLUMNS} FROM hub_jobs
                     WHERE state = ?1
                     ORDER BY priority DESC, created_at, job_id"
                ))
                .context("failed to prepare hub job list")?;
            let rows = statement
                .query_map(params![state], hub_job_from_row)
                .context("failed to list hub jobs")?;
            for row in rows {
                records.push(row.context("failed to read hub job row")?);
            }
        }
        None => {
            let mut statement = conn
                .prepare(&format!(
                    "SELECT {HUB_JOB_COLUMNS} FROM hub_jobs
                     ORDER BY priority DESC, created_at, job_id"
                ))
                .context("failed to prepare hub job list")?;
            let rows = statement
                .query_map([], hub_job_from_row)
                .context("failed to list hub jobs")?;
            for row in rows {
                records.push(row.context("failed to read hub job row")?);
            }
        }
    }
    Ok(records)
}

pub fn list_hub_jobs_for_node(conn: &Connection, node_id: &str) -> Result<Vec<HubJobRecord>> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {HUB_JOB_COLUMNS} FROM hub_jobs
             WHERE assigned_node_id = ?1
             ORDER BY priority DESC, created_at, job_id"
        ))
        .context("failed to prepare hub job node list")?;
    let rows = statement
        .query_map(params![node_id], hub_job_from_row)
        .context("failed to list hub jobs for node")?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row.context("failed to read hub job row")?);
    }
    Ok(records)
}

pub fn update_hub_job_state(
    conn: &Connection,
    job_id: &str,
    state: &str,
    assigned_node_id: Option<&str>,
    updated_at: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE hub_jobs
         SET state = ?2, assigned_node_id = ?3, updated_at = ?4
         WHERE job_id = ?1",
        params![job_id, state, assigned_node_id, updated_at],
    )
    .with_context(|| format!("failed to update hub job {job_id}"))?;
    Ok(())
}

pub fn upsert_route(conn: &Connection, record: &RouteRecord) -> Result<()> {
    conn.execute(
        "INSERT INTO routing_table (
            job_id,
            node_id,
            decision_id,
            reason,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
        ON CONFLICT(job_id) DO UPDATE SET
            node_id = excluded.node_id,
            decision_id = excluded.decision_id,
            reason = excluded.reason,
            updated_at = excluded.updated_at",
        params![
            &record.job_id,
            &record.node_id,
            &record.decision_id,
            &record.reason,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert route for job {}", record.job_id))?;
    Ok(())
}

pub(super) fn route_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RouteRecord> {
    Ok(RouteRecord {
        job_id: row.get(0)?,
        node_id: row.get(1)?,
        decision_id: row.get(2)?,
        reason: row.get(3)?,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
    })
}

pub fn get_route(conn: &Connection, job_id: &str) -> Result<Option<RouteRecord>> {
    conn.query_row(
        "SELECT job_id, node_id, decision_id, reason, created_at, updated_at
         FROM routing_table
         WHERE job_id = ?1
         LIMIT 1",
        params![job_id],
        route_from_row,
    )
    .optional()
    .with_context(|| format!("failed to read route for job {job_id}"))
}

pub fn list_routes(conn: &Connection) -> Result<Vec<RouteRecord>> {
    let mut statement = conn
        .prepare(
            "SELECT job_id, node_id, decision_id, reason, created_at, updated_at
             FROM routing_table
             ORDER BY updated_at DESC, job_id",
        )
        .context("failed to prepare routing table list")?;
    let rows = statement
        .query_map([], route_from_row)
        .context("failed to list routing table")?;
    let mut records = Vec::new();
    for row in rows {
        records.push(row.context("failed to read routing table row")?);
    }
    Ok(records)
}

pub fn upsert_scheduler_loop_state(
    conn: &Connection,
    record: &SchedulerLoopStateRecord,
) -> Result<()> {
    conn.execute(
        "INSERT INTO loop_state (
            loop_id,
            job_id,
            state,
            decision_id,
            target_json,
            preserved_subqueue_node_id,
            node_availability_json,
            reason,
            created_at,
            updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
        ON CONFLICT(loop_id) DO UPDATE SET
            job_id = excluded.job_id,
            state = excluded.state,
            decision_id = excluded.decision_id,
            target_json = excluded.target_json,
            preserved_subqueue_node_id = excluded.preserved_subqueue_node_id,
            node_availability_json = excluded.node_availability_json,
            reason = excluded.reason,
            updated_at = excluded.updated_at",
        params![
            &record.loop_id,
            &record.job_id,
            &record.state,
            &record.decision_id,
            &record.target_json,
            &record.preserved_subqueue_node_id,
            &record.node_availability_json,
            &record.reason,
            &record.created_at,
            &record.updated_at,
        ],
    )
    .with_context(|| format!("failed to upsert loop state {}", record.loop_id))?;
    Ok(())
}

pub fn get_scheduler_loop_state(
    conn: &Connection,
    loop_id: &str,
) -> Result<Option<SchedulerLoopStateRecord>> {
    conn.query_row(
        "SELECT
            loop_id,
            job_id,
            state,
            decision_id,
            target_json,
            preserved_subqueue_node_id,
            node_availability_json,
            reason,
            created_at,
            updated_at
         FROM loop_state
         WHERE loop_id = ?1
         LIMIT 1",
        params![loop_id],
        |row| {
            Ok(SchedulerLoopStateRecord {
                loop_id: row.get(0)?,
                job_id: row.get(1)?,
                state: row.get(2)?,
                decision_id: row.get(3)?,
                target_json: row.get(4)?,
                preserved_subqueue_node_id: row.get(5)?,
                node_availability_json: row.get(6)?,
                reason: row.get(7)?,
                created_at: row.get(8)?,
                updated_at: row.get(9)?,
            })
        },
    )
    .optional()
    .with_context(|| format!("failed to read loop state {loop_id}"))
}
