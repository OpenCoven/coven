use super::*;

pub(super) fn vacuum_store(
    coven_home: &Path,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    if let Some(pool) = pool {
        pool.clear();
    }
    let store_path = store_path(coven_home);
    match store::vacuum_store_path(&store_path) {
        Ok(report) => json_response(
            200,
            &json!({
                "ok": true,
                "eventIndexRebuilt": report.event_index_rebuilt,
                "integrityCheck": report.integrity_check,
            }),
        ),
        Err(error) => api_error(
            500,
            "store_vacuum_failed",
            "Failed to vacuum Coven store.",
            Some(json!({
                "storePath": store_path.display().to_string(),
                "error": error.to_string(),
            })),
        ),
    }
}

pub(super) fn generate_travel_profile(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let Some(familiar_id) = payload.get("familiarId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "familiarId is required.", None);
    };
    if familiar_id.trim().is_empty() {
        return api_error(400, "invalid_request", "familiarId is required.", None);
    }
    let workspace_id = payload
        .get("workspaceId")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("default");
    let expires_in_seconds = payload
        .get("expiresInSeconds")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(7 * 24 * 60 * 60);
    let stale_after_seconds = payload
        .get("staleAfterSeconds")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(2 * 24 * 60 * 60)
        .min(expires_in_seconds);

    let conn = store::open_store(&store_path(coven_home))?;
    let source_hub_id = store::get_or_insert_store_meta(
        &conn,
        "travel_source_hub_id",
        &format!("hub_{}", Uuid::new_v4()),
    )?;

    let now = UtcTime::now();
    let generated_at = now.nanos_z();
    let expires_at = (now + jiff::SignedDuration::from_secs(expires_in_seconds)).nanos_z();
    let stale_after = (now + jiff::SignedDuration::from_secs(stale_after_seconds)).nanos_z();
    let profile_id = format!("travel_{}", Uuid::new_v4());
    let source_revision = json!({
        "memoryRevision": format!("mem_{}", Uuid::new_v4()),
        "loopRevision": format!("loop_{}", Uuid::new_v4()),
    });
    let permissions = json!({
        "mode": "travel-read-only",
        "allowedLocalAgents": ["lightweight"],
        "allowMemoryOverwrite": false,
        "allowHeavyweightLocalWork": false,
    });
    let scope = json!({
        "familiarId": familiar_id,
        "workspaceId": workspace_id,
    });
    let source_hub = json!({
        "hubId": source_hub_id,
        "displayName": "Coven hub",
    });
    let memory_context: Vec<_> = crate::cockpit_sources::scan_memory(coven_home)?
        .into_iter()
        .filter(|memory| memory.familiar_id == familiar_id)
        .collect();
    let profile_payload = json!({
        "version": "0.1",
        "profileId": profile_id,
        "generatedAt": generated_at,
        "expiresAt": expires_at,
        "staleAfter": stale_after,
        "sourceHub": source_hub,
        "scope": scope,
        "sourceRevision": source_revision,
        "permissions": permissions,
        "payload": {
            "memoryContext": memory_context,
            "workspaceContext": [],
            "policyContext": [],
        },
    });
    let profile_bytes =
        serde_json::to_vec(&profile_payload).context("failed to serialize travel profile")?;
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&profile_bytes)
        .context("failed to compress travel profile")?;
    let compressed = encoder
        .finish()
        .context("failed to finish travel profile")?;
    let profile_blob = base64::engine::general_purpose::STANDARD.encode(&compressed);
    let mut hasher = Sha256::new();
    hasher.update(&compressed);
    let digest = hasher.finalize();
    let hex_digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let content_hash = format!("sha256:{hex_digest}");
    let profile_dir = coven_home.join("travel").join("profiles");
    std::fs::create_dir_all(&profile_dir)
        .with_context(|| format!("failed to create {}", profile_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile_dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to protect {}", profile_dir.display()))?;
    }
    let profile_path = profile_dir.join(format!("{profile_id}.json.gz"));
    std::fs::write(&profile_path, &compressed)
        .with_context(|| format!("failed to write {}", profile_path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&profile_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to protect {}", profile_path.display()))?;
    }
    let mut file_permissions = std::fs::metadata(&profile_path)
        .with_context(|| format!("failed to inspect {}", profile_path.display()))?
        .permissions();
    file_permissions.set_readonly(true);
    std::fs::set_permissions(&profile_path, file_permissions)
        .with_context(|| format!("failed to mark {} read-only", profile_path.display()))?;

    store::insert_travel_profile(
        &conn,
        &store::TravelProfileRecord {
            id: profile_id.clone(),
            familiar_id: familiar_id.to_string(),
            workspace_id: workspace_id.to_string(),
            version: "0.1".to_string(),
            generated_at: generated_at.clone(),
            expires_at: expires_at.clone(),
            stale_after: stale_after.clone(),
            source_hub_id: source_hub_id.clone(),
            source_revision_json: source_revision.to_string(),
            permissions_json: permissions.to_string(),
            payload_json: profile_payload["payload"].to_string(),
            encoding: "gzip+base64".to_string(),
            content_hash: content_hash.clone(),
            profile_blob: profile_blob.clone(),
            created_at: generated_at.clone(),
        },
    )?;

    json_response(
        201,
        &json!({
            "profileId": profile_id,
            "version": "0.1",
            "generatedAt": generated_at,
            "expiresAt": expires_at,
            "staleAfter": stale_after,
            "sourceHub": source_hub,
            "scope": scope,
            "sourceRevision": source_revision,
            "permissions": permissions,
            "encoding": "gzip+base64",
            "contentHash": content_hash,
            "profileBlob": profile_blob,
        }),
    )
}

pub(super) fn upload_travel_delta(
    coven_home: &Path,
    body: Option<&str>,
    query: &str,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let Some(profile_id) = payload.get("profileId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "profileId is required.", None);
    };
    let Some(source_hub_id) = payload.get("sourceHubId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "sourceHubId is required.", None);
    };
    let Some(client_id) = payload.get("clientId").and_then(Value::as_str) else {
        return api_error(400, "invalid_request", "clientId is required.", None);
    };

    let conn = store::open_store(&store_path(coven_home))?;
    let Some(profile) = store::get_travel_profile(&conn, profile_id)? else {
        return api_error(
            404,
            "travel_profile_not_found",
            "Travel profile was not found.",
            Some(json!({ "profileId": profile_id })),
        );
    };
    if profile.source_hub_id != source_hub_id {
        return api_error(
            409,
            "source_hub_mismatch",
            "Offline delta source hub does not match the travel profile.",
            Some(json!({
                "profileId": profile_id,
                "expectedSourceHubId": profile.source_hub_id,
                "sourceHubId": source_hub_id,
            })),
        );
    }
    if profile_freshness(&profile) == "expired" {
        return api_error(
            409,
            "travel_profile_expired",
            "Travel profile has expired and cannot accept offline deltas.",
            Some(json!({
                "profileId": profile_id,
                "expiresAt": profile.expires_at,
            })),
        );
    }

    let accepted_events = payload
        .get("events")
        .and_then(Value::as_array)
        .map(|events| events.len() as i64)
        .unwrap_or(0);
    let accepted_artifacts = payload
        .get("artifacts")
        .and_then(Value::as_array)
        .map(|artifacts| artifacts.len() as i64)
        .unwrap_or(0);
    let memory_review_state = if payload
        .get("proposedMemoryAdditions")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty())
    {
        "queued"
    } else {
        "none"
    };
    let state = match query_param(query, "state") {
        Some("handoff_pending") => "handoff_pending",
        Some("syncing_delta") => "syncing_delta",
        Some("hub_resumed") => "hub_resumed",
        Some(other) => {
            return api_error(
                400,
                "invalid_request",
                "travel delta state must be `handoff_pending`, `syncing_delta`, or `hub_resumed`.",
                Some(json!({ "state": other })),
            );
        }
        None if query_param(query, "defer") == Some("1") => "handoff_pending",
        None => "hub_resumed",
    };
    let now = current_timestamp();
    let delta_id = format!("delta_{}", Uuid::new_v4());
    let reconciliation_session_id = format!("travel-{delta_id}");
    store::insert_session(
        &conn,
        &store::SessionRecord {
            id: reconciliation_session_id.clone(),
            project_root: coven_home.to_string_lossy().into_owned(),
            harness: "travel".to_string(),
            title: format!("Travel delta from {client_id}"),
            status: "completed".to_string(),
            exit_code: Some(0),
            archived_at: None,
            created_at: now.clone(),
            updated_at: now.clone(),
            conversation_id: Some(client_id.to_string()),
            familiar_id: Some(profile.familiar_id.clone()),
            execution_binding: None,
            labels: vec!["travel".to_string(), "offline-delta".to_string()],
            visibility: "private".to_string(),
            external: false,
            transcript_path: None,
        },
    )?;
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        for event in events {
            insert_event(
                &conn,
                coven_home,
                &reconciliation_session_id,
                "travel.offline_event",
                event.clone(),
            )?;
        }
    }
    if let Some(artifacts) = payload.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            insert_event(
                &conn,
                coven_home,
                &reconciliation_session_id,
                "travel.offline_artifact",
                artifact.clone(),
            )?;
        }
    }
    store::insert_travel_delta(
        &conn,
        &store::TravelDeltaRecord {
            id: delta_id.clone(),
            profile_id: profile_id.to_string(),
            source_hub_id: source_hub_id.to_string(),
            client_id: client_id.to_string(),
            state: state.to_string(),
            raw_delta_json: payload.to_string(),
            accepted_events,
            accepted_artifacts,
            memory_review_state: memory_review_state.to_string(),
            canonical_memory_overwrite_applied: false,
            created_at: now.clone(),
            updated_at: now,
        },
    )?;

    json_response(
        202,
        &json!({
            "deltaId": delta_id,
            "state": state,
            "acceptedEvents": accepted_events,
            "acceptedArtifacts": accepted_artifacts,
            "memoryReviewState": memory_review_state,
            "canonicalMemoryOverwriteApplied": false,
            "reconciliationSessionId": reconciliation_session_id,
            "hubRevision": {
                "memoryRevision": format!("mem_{}", Uuid::new_v4()),
                "loopRevision": format!("loop_{}", Uuid::new_v4()),
            },
        }),
    )
}

pub(super) fn travel_state(
    coven_home: &Path,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let Some(client_id) = query_param(query, "clientId") else {
        return api_error(
            400,
            "invalid_request",
            "clientId query parameter is required.",
            None,
        );
    };
    with_read_store(pool, coven_home, |conn| {
        let latest = store::latest_travel_delta_for_client(conn, client_id)?;
        let requested_profile = match query_param(query, "profileId") {
            Some(profile_id) => match store::get_travel_profile(conn, profile_id)? {
                Some(profile) => Some(profile),
                None => {
                    return api_error(
                        404,
                        "travel_profile_not_found",
                        "Travel profile was not found.",
                        Some(json!({ "profileId": profile_id })),
                    );
                }
            },
            None => None,
        };
        let valid_states = [
            "hub_active",
            "travel_local",
            "travel_stale",
            "handoff_pending",
            "syncing_delta",
            "hub_resumed",
        ];
        match latest {
            Some(delta) => {
                let profile = match store::get_travel_profile(conn, &delta.profile_id)? {
                    Some(profile) => Some(profile),
                    None => requested_profile,
                };
                let freshness = profile.as_ref().map(profile_freshness).unwrap_or("unknown");
                let pending_delta_bytes =
                    if delta.state == "handoff_pending" || delta.state == "syncing_delta" {
                        delta.raw_delta_json.len()
                    } else {
                        0
                    };
                json_response(
                    200,
                    &json!({
                        "state": delta.state,
                        "profileId": delta.profile_id,
                        "pendingDeltaBytes": pending_delta_bytes,
                        "lastSyncError": null,
                        "hubReachable": true,
                        "profileFreshness": freshness,
                        "travelExecutionAllowed": freshness != "expired",
                        "validStates": valid_states,
                    }),
                )
            }
            None => {
                if let Some(profile) = requested_profile {
                    let freshness = profile_freshness(&profile);
                    let state = match freshness {
                        "fresh" => "travel_local",
                        "stale" | "expired" => "travel_stale",
                        _ => "travel_local",
                    };
                    json_response(
                        200,
                        &json!({
                            "state": state,
                            "profileId": profile.id,
                            "pendingDeltaBytes": 0,
                            "lastSyncError": null,
                            "hubReachable": false,
                            "profileFreshness": freshness,
                            "travelExecutionAllowed": freshness != "expired",
                            "validStates": valid_states,
                        }),
                    )
                } else {
                    json_response(
                        200,
                        &json!({
                            "state": "hub_active",
                            "profileId": null,
                            "pendingDeltaBytes": 0,
                            "lastSyncError": null,
                            "hubReachable": true,
                            "profileFreshness": "none",
                            "travelExecutionAllowed": true,
                            "validStates": valid_states,
                        }),
                    )
                }
            }
        }
    })
}

pub(super) fn profile_freshness(profile: &store::TravelProfileRecord) -> &'static str {
    if timestamp_is_past_or_now(&profile.expires_at) {
        "expired"
    } else if timestamp_is_past_or_now(&profile.stale_after) {
        "stale"
    } else {
        "fresh"
    }
}

pub(super) fn timestamp_is_past_or_now(timestamp: &str) -> bool {
    crate::timestamp::parse_rfc3339(timestamp)
        .map(|dt| dt <= UtcTime::now())
        .unwrap_or(true)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SchedulerDecisionRequest {
    pub(super) job_id: String,
    #[serde(default)]
    pub(super) required_capabilities: Vec<String>,
    #[serde(default)]
    pub(super) task_weight: Option<String>,
    #[serde(default)]
    pub(super) travel_state: Option<String>,
    #[serde(default)]
    pub(super) allow_heavyweight_local_work: bool,
    #[serde(default)]
    pub(super) nodes: Vec<SchedulerNodeInput>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SchedulerNodeInput {
    pub(super) node_id: String,
    pub(super) role: String,
    #[serde(default)]
    pub(super) available: bool,
    #[serde(default)]
    pub(super) capabilities: Vec<String>,
    #[serde(default)]
    pub(super) queue_pressure: i64,
    #[serde(default)]
    pub(super) battery_percent: Option<i64>,
    #[serde(default)]
    pub(super) power_source: Option<String>,
    #[serde(default)]
    pub(super) queued_job_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SchedulerRedispatchRequest {
    pub(super) loop_id: String,
    pub(super) job_id: String,
    pub(super) current_node_id: String,
    #[serde(default)]
    pub(super) required_capabilities: Vec<String>,
    #[serde(default)]
    pub(super) loop_resumable: bool,
    #[serde(default)]
    pub(super) nodes: Vec<SchedulerNodeInput>,
}

/// Load scheduler candidates from the persistent hub node registry (#301).
/// Used when a scheduler request omits its `nodes` snapshot, so ad-hoc
/// snapshots and hub-registered nodes share one source of truth. Subqueue
/// contents come from the persistent per-executor queues.
pub(super) fn scheduler_nodes_from_registry(
    conn: &rusqlite::Connection,
) -> Result<Vec<SchedulerNodeInput>> {
    let queued_by_node: std::collections::HashMap<String, Vec<String>> =
        store::list_executor_queues(conn)?
            .into_iter()
            .map(|queue| {
                let job_ids: Vec<String> =
                    serde_json::from_str(&queue.job_ids_json).unwrap_or_default();
                (queue.node_id, job_ids)
            })
            .collect();
    Ok(store::list_nodes(conn)?
        .into_iter()
        .map(|node| {
            let capabilities: Vec<String> =
                serde_json::from_str(&node.capabilities_json).unwrap_or_default();
            SchedulerNodeInput {
                queued_job_ids: queued_by_node
                    .get(&node.node_id)
                    .cloned()
                    .unwrap_or_default(),
                node_id: node.node_id,
                role: node.role,
                available: node.available,
                capabilities,
                queue_pressure: node.queue_pressure,
                battery_percent: None,
                power_source: None,
            }
        })
        .collect())
}

pub(super) fn scheduler_decision(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let mut request: SchedulerDecisionRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if request.job_id.trim().is_empty() {
        return api_error(400, "invalid_request", "jobId is required.", None);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let nodes_source = if request.nodes.is_empty() {
        request.nodes = scheduler_nodes_from_registry(&conn)?;
        "hub_registry"
    } else {
        "request_snapshot"
    };
    if request.nodes.is_empty() {
        return api_error(
            409,
            "no_scheduler_target",
            "No scheduler nodes were supplied and the hub node registry is empty.",
            Some(json!({ "jobId": request.job_id, "nodesSource": nodes_source })),
        );
    }

    let heavy_travel_local = request.task_weight.as_deref() == Some("heavyweight")
        && matches!(
            request.travel_state.as_deref(),
            Some("travel_local") | Some("travel_stale")
        )
        && !request.allow_heavyweight_local_work;
    let battery_blocked_any = request.nodes.iter().any(|node| {
        node.available
            && node_supports_capabilities(node, &request.required_capabilities)
            && travel_battery_blocks_laptop_local(node, request.travel_state.as_deref())
    });
    let mut candidates: Vec<&SchedulerNodeInput> = request
        .nodes
        .iter()
        .filter(|node| node.available)
        .filter(|node| node_supports_capabilities(node, &request.required_capabilities))
        .filter(|node| !(heavy_travel_local && node.role == "laptop_local"))
        .filter(|node| !travel_battery_blocks_laptop_local(node, request.travel_state.as_deref()))
        .collect();
    candidates.sort_by(|left, right| {
        left.queue_pressure
            .cmp(&right.queue_pressure)
            .then_with(|| scheduler_role_rank(&left.role).cmp(&scheduler_role_rank(&right.role)))
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    let Some(target_node) = candidates.first().copied() else {
        return api_error(
            409,
            "no_scheduler_target",
            "No available scheduler node matches the requested capabilities and policy.",
            Some(json!({
                "jobId": request.job_id,
                "requiredCapabilities": request.required_capabilities,
                "travelState": request.travel_state.unwrap_or_else(|| "hub_active".to_string()),
                "batteryAware": battery_blocked_any,
            })),
        );
    };

    let decision_id = format!("sched_{}", Uuid::new_v4());
    let target = json!({
        "role": target_node.role,
        "nodeId": target_node.node_id,
    });
    let travel_state = request
        .travel_state
        .clone()
        .unwrap_or_else(|| "hub_active".to_string());
    let inputs = json!({
        "requiredCapabilities": request.required_capabilities,
        "queuePressure": queue_pressure_label(target_node.queue_pressure),
        "travelState": travel_state,
        "taskWeight": request.task_weight.unwrap_or_else(|| "normal".to_string()),
        "nodesSource": nodes_source,
    });
    let reason = format!(
        "{} has required capability set and {} queue pressure",
        target_node.role,
        queue_pressure_label(target_node.queue_pressure)
    );
    let now = current_timestamp();
    let record = store::SchedulerDecisionRecord {
        id: decision_id,
        job_id: request.job_id,
        target_role: target_node.role.clone(),
        target_node_id: Some(target_node.node_id.clone()),
        target_json: target.to_string(),
        reason,
        inputs_json: inputs.to_string(),
        created_at: now,
    };
    store::insert_scheduler_decision(&conn, &record)?;
    let response = scheduler_decision_response(&record)?;
    json_response(201, &response)
}

pub(super) fn get_scheduler_decision(
    coven_home: &Path,
    decision_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    with_read_store(
        pool,
        coven_home,
        |conn| match store::get_scheduler_decision(conn, decision_id)? {
            Some(record) => json_response(200, &scheduler_decision_response(&record)?),
            None => api_error(
                404,
                "scheduler_decision_not_found",
                "Scheduler decision was not found.",
                Some(json!({ "decisionId": decision_id })),
            ),
        },
    )
}

pub(super) fn scheduler_redispatch(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let mut request: SchedulerRedispatchRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if request.loop_id.trim().is_empty() {
        return api_error(400, "invalid_request", "loopId is required.", None);
    }
    if request.job_id.trim().is_empty() {
        return api_error(400, "invalid_request", "jobId is required.", None);
    }
    let conn = store::open_store(&store_path(coven_home))?;
    let nodes_source = if request.nodes.is_empty() {
        request.nodes = scheduler_nodes_from_registry(&conn)?;
        "hub_registry"
    } else {
        "request_snapshot"
    };
    let Some(current_node) = request
        .nodes
        .iter()
        .find(|node| node.node_id == request.current_node_id)
    else {
        return api_error(
            400,
            "invalid_request",
            if nodes_source == "hub_registry" {
                "currentNodeId must refer to a node in the hub registry."
            } else {
                "currentNodeId must refer to a supplied node."
            },
            Some(json!({
                "currentNodeId": request.current_node_id,
                "nodesSource": nodes_source,
            })),
        );
    };
    let preserved_job_ids = if current_node.queued_job_ids.is_empty() {
        vec![request.job_id.clone()]
    } else {
        current_node.queued_job_ids.clone()
    };
    let node_availability: Vec<Value> = request
        .nodes
        .iter()
        .map(|node| {
            json!({
                "nodeId": node.node_id,
                "role": node.role,
                "available": node.available,
                "queuePressure": queue_pressure_label(node.queue_pressure),
            })
        })
        .collect();
    let mut candidates: Vec<&SchedulerNodeInput> = request
        .nodes
        .iter()
        .filter(|node| node.node_id != request.current_node_id)
        .filter(|node| node.available)
        .filter(|node| node_supports_capabilities(node, &request.required_capabilities))
        .collect();
    candidates.sort_by(|left, right| {
        left.queue_pressure
            .cmp(&right.queue_pressure)
            .then_with(|| scheduler_role_rank(&left.role).cmp(&scheduler_role_rank(&right.role)))
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    let target_node = candidates
        .first()
        .copied()
        .filter(|_| request.loop_resumable);
    let (state, target, reason) = match target_node {
        Some(node) => (
            "redispatched",
            json!({
                "role": node.role,
                "nodeId": node.node_id,
            }),
            format!(
                "{} went offline; redispatched resumable loop to {}",
                request.current_node_id, node.node_id
            ),
        ),
        None => (
            "paused",
            json!({
                "role": "paused",
                "nodeId": null,
            }),
            format!(
                "{} went offline; preserved subqueue and paused loop",
                request.current_node_id
            ),
        ),
    };
    let inputs = json!({
        "requiredCapabilities": request.required_capabilities,
        "failedNodeId": request.current_node_id,
        "loopResumable": request.loop_resumable,
        "nodeAvailability": node_availability,
        "nodesSource": nodes_source,
    });
    let now = current_timestamp();
    let decision_id = format!("sched_{}", Uuid::new_v4());
    let record = store::SchedulerDecisionRecord {
        id: decision_id.clone(),
        job_id: request.job_id.clone(),
        target_role: target["role"].as_str().unwrap_or("unknown").to_string(),
        target_node_id: target["nodeId"].as_str().map(str::to_string),
        target_json: target.to_string(),
        reason: reason.clone(),
        inputs_json: inputs.to_string(),
        created_at: now.clone(),
    };
    store::insert_scheduler_decision(&conn, &record)?;
    let preserved_job_ids_json =
        serde_json::to_string(&preserved_job_ids).context("failed to serialize preserved queue")?;
    store::upsert_executor_queue(
        &conn,
        &store::ExecutorQueueRecord {
            node_id: request.current_node_id.clone(),
            job_ids_json: preserved_job_ids_json,
            updated_at: now.clone(),
        },
    )?;
    let node_availability_json = serde_json::to_string(&node_availability)
        .context("failed to serialize node availability")?;
    store::upsert_scheduler_loop_state(
        &conn,
        &store::SchedulerLoopStateRecord {
            loop_id: request.loop_id.clone(),
            job_id: request.job_id.clone(),
            state: state.to_string(),
            decision_id: decision_id.clone(),
            target_json: target.to_string(),
            preserved_subqueue_node_id: request.current_node_id.clone(),
            node_availability_json,
            reason: reason.clone(),
            created_at: now.clone(),
            updated_at: now.clone(),
        },
    )?;
    // When the job is tracked in the hub's persistent global queue, keep the
    // hub job, routing table, and executor subqueues consistent with this
    // redispatch decision (#301).
    let hub_job_synced = crate::hub::apply_redispatch_outcome(
        &conn,
        &request.job_id,
        target["nodeId"].as_str(),
        &decision_id,
        &reason,
        &now,
    )?;
    json_response(
        202,
        &json!({
            "decisionId": decision_id,
            "state": state,
            "loopId": request.loop_id,
            "jobId": request.job_id,
            "target": target,
            "reason": reason,
            "preservedSubqueue": {
                "nodeId": request.current_node_id,
                "jobIds": preserved_job_ids,
            },
            "nodeAvailability": node_availability,
            "hubJobSynced": hub_job_synced,
            "createdAt": now,
        }),
    )
}

pub(super) fn get_scheduler_loop_state(
    coven_home: &Path,
    loop_id: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let (record, queue) = with_read_store(pool, coven_home, |conn| {
        let Some(record) = store::get_scheduler_loop_state(conn, loop_id)? else {
            return Ok((None, None));
        };
        let queue = store::get_executor_queue(conn, &record.preserved_subqueue_node_id)?;
        Ok((Some(record), queue))
    })?;
    let Some(record) = record else {
        return api_error(
            404,
            "scheduler_loop_not_found",
            "Scheduler loop state was not found.",
            Some(json!({ "loopId": loop_id })),
        );
    };
    let target: Value =
        serde_json::from_str(&record.target_json).context("failed to parse scheduler target")?;
    let node_availability: Value = serde_json::from_str(&record.node_availability_json)
        .context("failed to parse scheduler node availability")?;
    let job_ids: Value = match queue {
        Some(queue) => serde_json::from_str(&queue.job_ids_json)
            .context("failed to parse executor queue job ids")?,
        None => json!([]),
    };
    json_response(
        200,
        &json!({
            "decisionId": record.decision_id,
            "state": record.state,
            "loopId": record.loop_id,
            "jobId": record.job_id,
            "target": target,
            "reason": record.reason,
            "preservedSubqueue": {
                "nodeId": record.preserved_subqueue_node_id,
                "jobIds": job_ids,
            },
            "nodeAvailability": node_availability,
            "createdAt": record.created_at,
            "updatedAt": record.updated_at,
        }),
    )
}

pub(super) fn scheduler_decision_response(
    record: &store::SchedulerDecisionRecord,
) -> Result<Value> {
    let target: Value =
        serde_json::from_str(&record.target_json).context("failed to parse scheduler target")?;
    let inputs: Value =
        serde_json::from_str(&record.inputs_json).context("failed to parse scheduler inputs")?;
    Ok(json!({
        "decisionId": record.id,
        "jobId": record.job_id,
        "target": target,
        "reason": record.reason,
        "inputs": inputs,
        "createdAt": record.created_at,
    }))
}

pub(super) fn scheduler_role_rank(role: &str) -> i32 {
    match role {
        "compute_executor" => 0,
        "stationary_executor" => 1,
        "hub" => 2,
        "laptop_local" => 3,
        _ => 4,
    }
}

pub(super) fn node_supports_capabilities(
    node: &SchedulerNodeInput,
    required_capabilities: &[String],
) -> bool {
    required_capabilities.iter().all(|required| {
        node.capabilities
            .iter()
            .any(|capability| capability == required)
    })
}

pub(super) fn travel_battery_blocks_laptop_local(
    node: &SchedulerNodeInput,
    travel_state: Option<&str>,
) -> bool {
    if node.role != "laptop_local" {
        return false;
    }
    if !matches!(travel_state, Some("travel_local") | Some("travel_stale")) {
        return false;
    }
    if node.power_source.as_deref() != Some("battery") {
        return false;
    }
    node.battery_percent.is_some_and(|percent| percent <= 15)
}

pub(super) fn queue_pressure_label(queue_pressure: i64) -> &'static str {
    match queue_pressure {
        i64::MIN..=2 => "low",
        3..=6 => "medium",
        _ => "high",
    }
}
