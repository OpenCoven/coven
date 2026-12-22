use super::*;

pub(crate) fn launch_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
) -> Result<ApiResponse> {
    launch_session_with_executor(
        coven_home,
        body,
        authority,
        runtime.registration_writer(),
        &mut |launch, writer| match writer {
            Some(writer) => runtime.launch_session_with_writer(launch, writer),
            None => runtime.launch_session(launch),
        },
    )
}

pub(crate) fn launch_session_with_executor(
    coven_home: &Path,
    body: Option<&str>,
    authority: RequestAuthority,
    registration: Option<&store::registration::RegistrationWriter>,
    execute: &mut dyn FnMut(
        &SessionLaunch,
        Option<crate::maintenance_gate::WriterLease>,
    ) -> Result<()>,
) -> Result<ApiResponse> {
    // Client-side validation errors (malformed JSON, bad fields,
    // unsupported launchMode, malformed `conversation` object, …) must
    // become structured 400 responses. Bubbling them up as Err crashes
    // the daemon, since the api-server loop `?`-propagates errors out
    // of the accept loop and terminates the process.
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    if payload.get("sessionPolicy").is_some() {
        return api_error(
            400,
            "invalid_request",
            "sessionPolicy is not accepted on legacy launch; use /api/v1/sessions/restricted.",
            None,
        );
    }
    if let Some(value) = payload.get("executionBinding") {
        let binding = match crate::execution_binding::parse(value) {
            Ok(binding) => binding,
            Err(error) => return execution_binding_error(error),
        };
        let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
        if let Err(field) = validate_binding_relationship(&binding, raw_caller_familiar_id) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": [field] })),
            );
        }
        let raw_familiar_id = raw_top_level_familiar_id(&payload);
        if raw_familiar_id.is_none_or(|value| value.is_empty() || value.trim() != value) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        }
        if raw_familiar_id != Some(binding.familiar_id.as_str()) {
            return execution_binding_mismatch("executionBinding.familiarId");
        }
        if payload.get("requestAdoption").is_some() {
            return request_adoption_invalid("requestAdoption");
        }
        return request_adoption_required();
    }
    if payload.get("requestAdoption").is_some() {
        return request_adoption_invalid("executionBinding");
    }
    if (payload.get("launchPolicy").is_some() || payload.get("writeScope").is_some())
        && !authority.allows_session_launch_policy()
    {
        return api_error(
            403,
            "forbidden",
            if payload.get("launchPolicy").is_some() {
                "launchPolicy is accepted only over the owner-gated local IPC transport."
            } else {
                "writeScope is accepted only over the owner-gated local IPC transport."
            },
            None,
        );
    }
    let mut launch = match session_launch_from_payload(&payload) {
        Ok(launch) => launch,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    // Task 3 (#728): optional execution-binding parse. Closed-shape/contract/
    // syntax/expiry validation (execution_binding::parse +
    // validate_not_expired), then the root/child cross-field rule, both run
    // before familiar resolution — `SessionLaunch`/runtime metadata stay
    // free of this proof, per the normative launch precedence (§5.1).
    let execution_binding = match payload.get("executionBinding") {
        Some(value) => match crate::execution_binding::parse(value).and_then(|binding| {
            binding.validate_not_expired(UtcTime::now())?;
            Ok(binding)
        }) {
            Ok(binding) => Some(binding),
            Err(error) => return execution_binding_error(error),
        },
        None => None,
    };
    // The root/child cross-field rule and parent correlation (below) must
    // read `callerFamiliarId` at its raw, byte-exact presence — never
    // through `SessionLaunch.caller_familiar_id`, which trims/collapses for
    // its unrelated legacy unbound-launch display purpose (recorded as a
    // Coven Call later in this function) and must keep doing so unchanged.
    let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
    if let Some(binding) = execution_binding.as_ref() {
        if let Err(field) = validate_binding_relationship(binding, raw_caller_familiar_id) {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": [field] })),
            );
        }
        // Task 5 (#728): a bound launch must never accept a top-level
        // `familiarId` that only matches after the legacy unbound-launch
        // trim (§2.4, §3.1 no-normalization rule). Compare the raw,
        // byte-exact payload value against the trimmed value
        // `SessionLaunch.familiar_id` already holds (and that
        // `resolve_familiar` below would otherwise silently accept); any
        // difference — leading/trailing whitespace, or any other value
        // that only normalizes into a match — is rejected as
        // `execution_binding_invalid` naming `familiarId`, before
        // resolution, the runtime, or the store. Unbound launches never
        // take this branch and keep their existing trim/collapse-to-None
        // behavior unchanged.
        if raw_top_level_familiar_id(&payload) != launch.familiar_id.as_deref() {
            return api_error(
                400,
                "execution_binding_invalid",
                "Execution binding is invalid.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        }
    }
    let familiar_ctx =
        match session_launch::resolve_familiar(coven_home, launch.familiar_id.as_deref()) {
            Ok(familiar_ctx) => familiar_ctx,
            Err(session_launch::FamiliarError::Unknown { familiar_id, error }) => {
                // A bound launch gets a generic answer: echoing the submitted
                // id back, plus a resolver message that distinguishes "no such
                // familiar" from other failures, turns this endpoint into a
                // familiar-existence oracle for a caller that already proved
                // only its binding. Unbound launches keep the exact legacy
                // message and details for backward compatibility.
                if execution_binding.is_some() {
                    return api_error(
                        400,
                        "unknown_familiar",
                        "Familiar was not found.",
                        Some(json!({ "fields": ["familiarId"] })),
                    );
                }
                return api_error(
                    400,
                    "unknown_familiar",
                    &error.to_string(),
                    Some(json!({ "familiarId": familiar_id })),
                );
            }
            Err(session_launch::FamiliarError::LookupFailed(error)) => {
                return api_error(500, "familiar_lookup_failed", &error.to_string(), None);
            }
        };
    launch.familiar_id = familiar_ctx.as_ref().map(|familiar| familiar.id.clone());
    // Task 3 (#728): canonical familiar equality and, for a child binding,
    // parent lookup + exact correlation (§2.4). This only opens (and
    // thereby initializes) the store when there is an actual parent to look
    // up, i.e. a child binding — an unbound or root-bound launch must not
    // create any store side effect ahead of the maintenance gate below, per
    // the existing maintenance-before-store-open precedence (§5.1).
    let mut opened_conn: Option<rusqlite::Connection> = None;
    if let Some(binding) = execution_binding.as_ref() {
        let Some(familiar) = familiar_ctx.as_ref() else {
            return api_error(
                400,
                "execution_binding_invalid",
                "Bound launch requires familiarId.",
                Some(json!({ "fields": ["familiarId"] })),
            );
        };
        if binding.familiar_id != familiar.id {
            return execution_binding_mismatch("executionBinding.familiarId");
        }
        if let Some(parent) = binding.parent.as_ref() {
            let conn = store::open_store(&store_path(coven_home))?;
            // Advisory pre-gate check, preserving the approved external
            // precedence (§5.1): fail fast on an already-invalid parent
            // reference before ever taking the maintenance gate. This is
            // *not* the authoritative check — a concurrent writer can still
            // sacrifice/delete `parent` between here and the maintenance
            // gate below, which is why the identical correlation runs again,
            // atomically with the child insert, inside a transaction after
            // the gate is acquired (see the `record.execution_binding`
            // revalidation near the insert below).
            // `validate_binding_relationship` already required
            // `raw_caller_familiar_id` to be an exact, present string for a
            // child binding, so `as_str()` is never the `Absent`/`Invalid`
            // case here.
            if let Err(response) =
                correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
            {
                return Ok(response);
            }
            opened_conn = Some(conn);
            // Test-only failpoint (issue #728 BLOCKER 1, final review): a
            // no-op in every non-test build. Deterministic concurrency tests
            // hook this to run a real concurrent write — e.g. sacrificing
            // this exact parent through a second connection — landing
            // precisely in the window this blocker closes: "between initial
            // validation and final insertion". See the in-transaction
            // revalidation immediately before the child insert below, which
            // is what actually protects against that window, not this
            // advisory check.
            parent_correlation_advisory_check_completed_failpoint();
        }
    }
    let writer = match crate::maintenance_gate::MaintenanceGate::discover_optional(Path::new(
        &launch.project_root,
    ))
    .and_then(|gate| match gate {
        Some(gate) => gate
            .acquire_writer(format!("daemon-session-{}", launch.id), "session")
            .map(Some),
        None => Ok(None),
    }) {
        Ok(writer) => writer,
        Err(error) => {
            let gate_error = error.downcast_ref::<crate::maintenance_gate::GateError>();
            let (code, details) = match gate_error {
                Some(crate::maintenance_gate::GateError::OwnerHeld(owner)) => (
                    "maintenance_locked",
                    Some(json!({ "owner": owner, "sessionId": launch.id })),
                ),
                Some(_) => (
                    "maintenance_state_invalid",
                    Some(json!({ "sessionId": launch.id })),
                ),
                None => (
                    "maintenance_gate_unavailable",
                    Some(json!({ "sessionId": launch.id })),
                ),
            };
            return api_error(423, code, &error.to_string(), details);
        }
    };
    let now = current_timestamp();
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: launch.id.clone(),
        project_root: launch.project_root.clone(),
        harness: launch.harness.clone(),
        title: launch.title.clone(),
        status: "running".to_string(),
        now,
        conversation_id: launch.conversation_id.clone(),
        familiar_id: familiar_ctx.as_ref().map(|familiar| familiar.id.clone()),
        execution_binding,
        labels: Vec::new(),
        visibility: None,
    });
    // Bound launches own their parent transaction. Delegations keep their
    // connection for Calls settlement. Only an independent launch borrows
    // the daemon writer, after maintenance admission and before execution.
    let path = store_path(coven_home);
    let shared = registration
        .filter(|_| record.execution_binding.is_none() && launch.caller_familiar_id.is_none());
    let dedicated = if let Some(shared) = shared {
        let result = shared.with_connection(&path, |conn| {
            crate::dispatch::or_reserved(store::insert_session(conn, &record))
        })?;
        if let Err(response) = result {
            return Ok(response);
        }
        None
    } else {
        let mut conn = match opened_conn {
            Some(conn) => conn,
            None => store::open_store(&path)?,
        };
        match record
            .execution_binding
            .as_ref()
            .and_then(|binding| binding.parent.as_ref())
        {
            Some(parent) => {
                // BLOCKER 1 (#728 final review): the pre-gate correlation above
                // is advisory only — a concurrent writer can sacrifice/delete
                // `parent`'s session between that check and this insert. Re-read
                // and revalidate it here, inside a SQLite IMMEDIATE transaction
                // on the very connection that performs the insert, and commit
                // both together. That makes final parent validation and child
                // admission a single atomic unit against concurrent writers,
                // with no persistent FK/uniqueness constraint added to the
                // schema.
                let caller_familiar_id = raw_caller_familiar_id.as_str();
                let tx =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                if let Err(response) = correlate_child_parent(&tx, parent, caller_familiar_id)? {
                    // Dropping `tx` without calling `commit()` rolls it back:
                    // no child row is ever inserted on a revalidation failure.
                    return Ok(response);
                }
                // A root a dispatch holds is refused here (#2095); dropping
                // `tx` rolls the admission back.
                if let Err(response) =
                    crate::dispatch::or_reserved(store::insert_session(&tx, &record))?
                {
                    return Ok(response);
                }
                tx.commit()?;
            }
            None => {
                if let Err(response) =
                    crate::dispatch::or_reserved(store::insert_session(&conn, &record))?
                {
                    return Ok(response);
                }
            }
        }
        Some(conn)
    };
    if let Err(error) = execute(&launch, writer) {
        // Don't propagate to the accept loop — that crashes the daemon.
        // Runtime launch failures are user-facing (missing harness CLI,
        // missing auth, child closed stdin during stream-mode init):
        // mark the session row failed and return a structured response
        // so the client surfaces the cause and the daemon stays up.
        // Cancellation can win while a large launch-time stdin prompt is
        // still being delivered. Preserve that terminal decision: only a row
        // that is still owned by the failing launch may transition to failed.
        let ownership_retained = error
            .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
            .is_some();
        if !ownership_retained {
            // Launch may have exhausted the process descriptor limit. Reuse
            // the admission connection instead of requiring a fresh open.
            let fail = |conn: &rusqlite::Connection| {
                store::update_session_status_if_current(
                    conn,
                    &record.id,
                    "running",
                    "failed",
                    None,
                    &current_timestamp(),
                )
            };
            if let Some(conn) = dedicated {
                fail(&conn)?;
            } else {
                shared
                    .context("missing launch writer")?
                    .with_connection(&path, fail)?;
            }
        }
        return api_error(
            500,
            "launch_failed",
            &error.to_string(),
            Some(json!({ "sessionId": record.id })),
        );
    }
    // Record the inter-familiar delegation as a Coven Call. Best-effort: a
    // write failure must not abort a successful launch.
    if let (Some(caller_id), Some(callee_id), Some(conn)) =
        (&launch.caller_familiar_id, &launch.familiar_id, dedicated)
    {
        if let Err(_err) = crate::coven_calls::emit_running_from(
            coven_home,
            &conn,
            caller_id,
            callee_id,
            &launch.prompt,
            Some(record.id.as_str()),
            None,
        ) {
            eprintln!("[coven-calls] warn: failed to record delegation: {_err}");
        }
        // A harness can be done before this point, and its exit then found
        // no call to close.
        crate::coven_calls::settle_session_or_warn(coven_home, &conn, &record.id, None);
    }
    json_response(201, &record)
}

pub(crate) fn validate_adopted_launch_structure(payload: &Value) -> Result<()> {
    let object = payload
        .as_object()
        .context("request body must be a JSON object")?;
    for field in ["projectRoot", "harness", "prompt"] {
        if object
            .get(field)
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .is_none()
        {
            anyhow::bail!("request body requires string field `{field}`");
        }
    }
    for field in [
        "cwd",
        "model",
        "title",
        "conversationId",
        "familiarId",
        "callerFamiliarId",
        "launchMode",
    ] {
        if object.get(field).is_some_and(|value| !value.is_string()) {
            anyhow::bail!("request body field `{field}` must be a string");
        }
    }
    if let Some(conversation) = object.get("conversation").filter(|value| !value.is_null()) {
        let conversation = conversation
            .as_object()
            .context("conversation must be an object with `mode` and `id` fields")?;
        for field in ["mode", "id"] {
            if !conversation.get(field).is_some_and(Value::is_string) {
                anyhow::bail!("conversation.{field} must be a string");
            }
        }
    }
    if let Some(policy) = object.get("launchPolicy") {
        let policy = policy
            .as_object()
            .context("launchPolicy must be an object")?;
        for field in ["approval", "sandbox"] {
            if !policy.get(field).is_some_and(Value::is_string) {
                anyhow::bail!("launchPolicy.{field} must be a string");
            }
        }
        if let Some(add_dirs) = policy.get("addDirs") {
            let add_dirs = add_dirs
                .as_array()
                .context("launchPolicy.addDirs must be an array of strings")?;
            if add_dirs.iter().any(|value| !value.is_string()) {
                anyhow::bail!("launchPolicy.addDirs must be an array of strings");
            }
        }
    }
    Ok(())
}

pub(super) fn request_adoption_error(
    error: crate::request_adoption::ValidationError,
) -> Result<ApiResponse> {
    use crate::request_adoption::ValidationError;
    let (code, path) = match error {
        ValidationError::Unsupported { path } => ("request_adoption_unsupported", path),
        ValidationError::Missing { path } | ValidationError::Invalid { path } => {
            ("request_adoption_invalid", path)
        }
    };
    api_error(
        400,
        code,
        "Request adoption is invalid.",
        Some(json!({ "fields": [path] })),
    )
}

pub(super) fn request_adoption_invalid(field: &'static str) -> Result<ApiResponse> {
    api_error(
        400,
        "request_adoption_invalid",
        "Request adoption is invalid.",
        Some(json!({ "fields": [field] })),
    )
}

pub(super) fn request_adoption_required() -> Result<ApiResponse> {
    api_error(
        400,
        "request_adoption_required",
        "Bound operation requires requestAdoption.",
        Some(json!({ "fields": ["requestAdoption"] })),
    )
}

pub(super) fn adoption_conflict(field: &'static str) -> Result<ApiResponse> {
    api_error(
        409,
        "request_adoption_conflict",
        "Request adoption conflicts with retained evidence.",
        Some(json!({ "fields": [field] })),
    )
}

pub(super) fn post_adoption_error(status: u16, code: &str, message: &str) -> Result<ApiResponse> {
    api_error(
        status,
        code,
        message,
        Some(json!({ "adopted": true, "delivery": "not_asserted" })),
    )
}

pub(super) fn adopted_launch_resolution(
    conn: &rusqlite::Connection,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    match store::resolve_launch_adoption_with_authority(
        conn,
        adoption,
        binding,
        expected_authority_id,
    )? {
        store::AdoptionResolution::Absent => Ok(None),
        store::AdoptionResolution::Fenced => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )?))
        }
        store::AdoptionResolution::AuthorityLost => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )?))
        }
        store::AdoptionResolution::Replay { session, .. } => {
            Ok(Some(json_response(200, &session)?))
        }
        store::AdoptionResolution::Conflict { field } => Ok(Some(adoption_conflict(field)?)),
    }
}

pub(super) fn adopted_launch_read_resolution(
    conn: &mut rusqlite::Connection,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    // Consume the transaction before returning so no read snapshot crosses
    // into the adoption gate or mutable admission work.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let resolution = adopted_launch_resolution(&tx, adoption, binding, expected_authority_id);
    tx.rollback()
        .context("failed to close adopted launch read transaction")?;
    resolution
}

pub(crate) fn launch_adopted_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    authority: RequestAuthority,
    expected_authority_id: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = validate_adopted_launch_structure(&payload) {
        return api_error(400, "invalid_request", &error.to_string(), None);
    }

    let Some(adoption_value) = payload.get("requestAdoption") else {
        return request_adoption_required();
    };
    let Some(binding_value) = payload.get("executionBinding") else {
        return request_adoption_invalid("executionBinding");
    };
    let binding = match crate::execution_binding::parse(binding_value) {
        Ok(binding) => binding,
        Err(error) => return execution_binding_error(error),
    };
    let adoption = match crate::request_adoption::parse(adoption_value) {
        Ok(adoption) => adoption,
        Err(error) => return request_adoption_error(error),
    };
    if adoption.request_digest != binding.request_digest {
        return request_adoption_invalid("requestAdoption.requestDigest");
    }

    let raw_caller_familiar_id = raw_caller_familiar_id(&payload);
    if let Err(field) = validate_binding_relationship(&binding, raw_caller_familiar_id) {
        return api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": [field] })),
        );
    }
    let raw_familiar_id = raw_top_level_familiar_id(&payload);
    if raw_familiar_id.is_none_or(|value| value.is_empty() || value.trim() != value) {
        return api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": ["familiarId"] })),
        );
    }
    if raw_familiar_id != Some(binding.familiar_id.as_str()) {
        return execution_binding_mismatch("executionBinding.familiarId");
    }

    // Replay and retained conflicts are immutable evidence, so resolve them
    // before consulting any mutable launch admission state.
    let mut conn = store::open_store(&store_path(coven_home))?;
    if let Some(response) =
        adopted_launch_read_resolution(&mut conn, &adoption, &binding, expected_authority_id)?
    {
        return Ok(response);
    }

    let attempt_scope = [
        binding.principal_ref.as_str(),
        binding.project_digest.as_str(),
        binding.graph_id.as_str(),
        binding.node_id.as_str(),
        binding.attempt_id.as_str(),
    ];
    let adoption_gate = if let Some(deadline) = deadline {
        crate::adoption_gate::AdoptionGate::acquire_until(
            coven_home,
            &adoption.key,
            Some(&attempt_scope),
            deadline,
        )
        .map_err(|error| match error {
            crate::adoption_gate::GateAcquireError::Busy => {
                crate::adoption_resolution::ResolutionError::Busy
            }
            crate::adoption_gate::GateAcquireError::Io => {
                crate::adoption_resolution::ResolutionError::Store
            }
        })?
    } else {
        crate::adoption_gate::AdoptionGate::acquire(
            coven_home,
            &adoption.key,
            Some(&attempt_scope),
        )?
    };
    if let Some(response) =
        adopted_launch_read_resolution(&mut conn, &adoption, &binding, expected_authority_id)?
    {
        return Ok(response);
    }

    // The gate, but no SQLite writer transaction, remains held across mutable
    // filesystem, harness, roster, parent, and maintenance admission.
    if (payload.get("launchPolicy").is_some() || payload.get("writeScope").is_some())
        && !authority.allows_session_launch_policy()
    {
        return api_error(
            403,
            "forbidden",
            if payload.get("launchPolicy").is_some() {
                "launchPolicy is accepted only over the owner-gated local IPC transport."
            } else {
                "writeScope is accepted only over the owner-gated local IPC transport."
            },
            None,
        );
    }
    let mut launch = match session_launch_from_payload(&payload) {
        Ok(launch) => launch,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = binding.validate_not_expired(UtcTime::now()) {
        return execution_binding_error(error);
    }
    let familiar_ctx =
        match session_launch::resolve_familiar(coven_home, launch.familiar_id.as_deref()) {
            Ok(familiar_ctx) => familiar_ctx,
            Err(session_launch::FamiliarError::Unknown { .. }) => {
                return api_error(
                    400,
                    "unknown_familiar",
                    "Familiar was not found.",
                    Some(json!({ "fields": ["familiarId"] })),
                );
            }
            Err(session_launch::FamiliarError::LookupFailed(_)) => {
                return api_error(
                    500,
                    "familiar_lookup_failed",
                    "Familiar lookup failed.",
                    None,
                );
            }
        };
    let Some(familiar) = familiar_ctx.as_ref() else {
        return api_error(
            400,
            "execution_binding_invalid",
            "Bound launch requires familiarId.",
            Some(json!({ "fields": ["familiarId"] })),
        );
    };
    if binding.familiar_id != familiar.id {
        return execution_binding_mismatch("executionBinding.familiarId");
    }
    launch.familiar_id = Some(familiar.id.clone());

    if let Some(parent) = binding.parent.as_ref() {
        if let Err(response) =
            correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
        {
            return Ok(response);
        }
        parent_correlation_advisory_check_completed_failpoint();
    }

    let writer = match crate::maintenance_gate::MaintenanceGate::discover_optional(Path::new(
        &launch.project_root,
    ))
    .and_then(|gate| match gate {
        Some(gate) => gate
            .acquire_writer(format!("daemon-session-{}", launch.id), "session")
            .map(Some),
        None => Ok(None),
    }) {
        Ok(writer) => writer,
        Err(error) => {
            if let Some(response) = adopted_launch_read_resolution(
                &mut conn,
                &adoption,
                &binding,
                expected_authority_id,
            )? {
                return Ok(response);
            }
            let gate_error = error.downcast_ref::<crate::maintenance_gate::GateError>();
            let (code, details) = match gate_error {
                Some(crate::maintenance_gate::GateError::OwnerHeld(owner)) => (
                    "maintenance_locked",
                    Some(json!({ "owner": owner, "sessionId": launch.id })),
                ),
                Some(_) => (
                    "maintenance_state_invalid",
                    Some(json!({ "sessionId": launch.id })),
                ),
                None => (
                    "maintenance_gate_unavailable",
                    Some(json!({ "sessionId": launch.id })),
                ),
            };
            return api_error(423, code, &error.to_string(), details);
        }
    };
    #[cfg(test)]
    if writer.is_some() {
        adopted_launch_maintenance_acquired_test_hook();
    }

    let now = current_timestamp();
    let record = session_launch::new_session_record(session_launch::NewSessionParams {
        id: launch.id.clone(),
        project_root: launch.project_root.clone(),
        harness: launch.harness.clone(),
        title: launch.title.clone(),
        status: "created".to_string(),
        now: now.clone(),
        conversation_id: launch.conversation_id.clone(),
        familiar_id: familiar_ctx.as_ref().map(|familiar| familiar.id.clone()),
        execution_binding: Some(binding.clone()),
        labels: Vec::new(),
        visibility: None,
    });
    // Every final admission joins one FULL transaction, revalidates the saved
    // authority and exclusions, and commits before the runtime boundary.
    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Busy,
            );
        }
        conn.busy_timeout(remaining.min(std::time::Duration::from_secs(5)))?;
    }
    crate::adoption_resolution::before_admission_commit();
    let retained_response = store::durable_transaction(&conn, || {
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(crate::adoption_resolution::ResolutionError::Busy.into());
        }
        if let Some(response) =
            adopted_launch_resolution(&conn, &adoption, &binding, expected_authority_id)?
        {
            return Ok(Some(response));
        }
        if let Some(parent) = binding.parent.as_ref() {
            if let Err(response) =
                correlate_child_parent(&conn, parent, raw_caller_familiar_id.as_str())?
            {
                return Ok(Some(response));
            }
        }
        if let Err(response) = crate::dispatch::or_reserved(store::insert_session(&conn, &record))?
        {
            // Nothing was written in this transaction, so the adoption key
            // stays unused and a later retry is a first attempt.
            return Ok(Some(response));
        }
        store::insert_launch_adoption(
            &conn,
            &Uuid::new_v4().to_string(),
            &record.id,
            &adoption,
            &binding,
            &now,
        )?;
        #[cfg(all(test, unix))]
        crate::adoption_resolution::faults::pause(
            crate::adoption_resolution::faults::FaultBoundary::BeforeAdoptionCommit,
        );
        Ok(None)
    })?;
    if let Some(response) = retained_response {
        return Ok(response);
    }
    // A replay may now observe durable `created`. The adopted runtime invokes
    // the terminal-safe publication callback at its exact ownership boundary.
    drop(adoption_gate);
    #[cfg(all(test, unix))]
    crate::adoption_resolution::faults::pause(
        crate::adoption_resolution::faults::FaultBoundary::AfterAdoptionCommitBeforeRuntime,
    );

    let mut ownership_callback_invoked = false;
    let mut ownership_publication_failed = false;
    let mut publish_runtime_ownership = || -> Result<()> {
        if ownership_callback_invoked {
            ownership_publication_failed = true;
            return Err(anyhow::Error::new(RuntimeOwnershipPublicationError));
        }
        ownership_callback_invoked = true;
        match store::update_session_status_if_current(
            &conn,
            &record.id,
            "created",
            "running",
            None,
            &current_timestamp(),
        ) {
            Ok(_) => Ok(()),
            Err(_) => {
                ownership_publication_failed = true;
                Err(anyhow::Error::new(RuntimeOwnershipPublicationError))
            }
        }
    };
    let launch_result =
        runtime.launch_adopted_session(&launch, writer, &mut publish_runtime_ownership);
    if let Err(error) = launch_result {
        if ownership_publication_failed
            || error
                .downcast_ref::<RuntimeOwnershipPublicationError>()
                .is_some()
        {
            return post_adoption_error(
                500,
                "launch_failed",
                "Session runtime status could not be persisted after adoption.",
            );
        }
        // A retained-ownership error means the runtime registry may still own
        // a killable handle, so `failed` would incorrectly fence cleanup.
        let ownership_retained = error
            .downcast_ref::<crate::daemon::RuntimeOwnershipRetainedError>()
            .is_some();
        if !ownership_retained {
            let expected = if ownership_callback_invoked {
                "running"
            } else {
                "created"
            };
            let _ = store::update_session_status_if_current(
                &conn,
                &record.id,
                expected,
                "failed",
                None,
                &current_timestamp(),
            );
        }
        return post_adoption_error(
            500,
            "launch_failed",
            "Session runtime launch failed after adoption.",
        );
    }

    if !ownership_callback_invoked {
        return post_adoption_error(
            500,
            "launch_failed",
            "Session runtime status could not be persisted after adoption.",
        );
    }

    if let (Some(caller_id), Some(callee_id)) = (&launch.caller_familiar_id, &launch.familiar_id) {
        if let Err(_error) = crate::coven_calls::emit_running_from(
            coven_home,
            &conn,
            caller_id,
            callee_id,
            &launch.prompt,
            Some(record.id.as_str()),
            None,
        ) {
            eprintln!("[coven-calls] warn: failed to record adopted delegation");
        }
        // As for a plain launch: the session may already have ended.
        crate::coven_calls::settle_session_or_warn(coven_home, &conn, &record.id, None);
    }

    let persisted = match store::get_session(&conn, &record.id) {
        Ok(Some(persisted)) => persisted,
        Ok(None) | Err(_) => {
            return post_adoption_error(
                500,
                "launch_failed",
                "Session state could not be read after adoption.",
            );
        }
    };
    json_response(201, &persisted)
}

/// Maps a shape/contract/expiry violation from `execution_binding::parse` (or
/// `validate_not_expired`) onto the O2 error codes (§7): `Missing`/`Invalid`
/// become `400 execution_binding_invalid`, `Unsupported` becomes
/// `400 execution_binding_unsupported`, and `Expired` becomes
/// `409 execution_binding_expired`. Details name only the static field path —
/// never a caller-supplied value or digest.
pub(super) fn execution_binding_error(
    error: crate::execution_binding::ValidationError,
) -> Result<ApiResponse> {
    use crate::execution_binding::ValidationError;
    match error {
        ValidationError::Invalid { path } | ValidationError::Missing { path } => api_error(
            400,
            "execution_binding_invalid",
            "Execution binding is invalid.",
            Some(json!({ "fields": [path] })),
        ),
        ValidationError::Unsupported { path } => api_error(
            400,
            "execution_binding_unsupported",
            "Execution binding contract is unsupported.",
            Some(json!({ "fields": [path] })),
        ),
        ValidationError::Expired { path } => api_error(
            409,
            "execution_binding_expired",
            "Execution binding has expired.",
            Some(json!({ "fields": [path] })),
        ),
    }
}

/// `409 execution_binding_mismatch` naming only the mismatched field `path`
/// (never a value or digest), per §7.
pub(super) fn execution_binding_mismatch(path: &'static str) -> Result<ApiResponse> {
    api_error(
        409,
        "execution_binding_mismatch",
        "Execution binding does not match the stored session.",
        Some(json!({ "fields": [path] })),
    )
}

/// Correlates a child binding's `parent.*` fields against the session
/// referenced by `parent.session_id` (issue #728 Task 3, §2.4), reading
/// through `conn` — a plain connection for the advisory pre-gate check, or a
/// SQLite IMMEDIATE transaction for the authoritative revalidation performed
/// immediately before the child row is inserted (BLOCKER 1, final review).
/// Both call sites in `launch_session` share this single implementation so
/// the rules, error codes, and field paths cannot drift between them.
///
/// Correlates against the referenced parent's own `SessionRecord.familiar_id`
/// — the canonical id Coven actually persisted for that session — never
/// against the parent binding's internal `executionBinding.familiarId`,
/// which is an independent, Psyche-opaque value that may legitimately
/// differ. `caller_familiar_id` must already be an exact, present string for
/// a child binding (`validate_binding_relationship` enforces this before
/// either call site runs), so a `None` here can only ever fail correlation,
/// never bypass it.
///
/// Returns `Ok(Err(response))` — never a bare `Err` — for every correlation
/// failure, so a caller can propagate the exact structured API response
/// without constructing it twice or leaking the parent/caller values it
/// deliberately omits from every response body.
pub(super) fn correlate_child_parent(
    conn: &rusqlite::Connection,
    parent: &crate::execution_binding::ExecutionBindingParent,
    caller_familiar_id: Option<&str>,
) -> Result<std::result::Result<(), ApiResponse>> {
    let Some(parent_session) = store::get_session(conn, &parent.session_id)? else {
        return Ok(Err(api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "fields": ["parent.sessionId"] })),
        )?));
    };
    let Some(parent_binding) = parent_session.execution_binding.as_ref() else {
        return Ok(Err(execution_binding_mismatch("parent.sessionId")?));
    };
    if parent_session.familiar_id.as_deref() != caller_familiar_id {
        return Ok(Err(execution_binding_mismatch("callerFamiliarId")?));
    }
    if parent_binding.graph_id != parent.graph_id {
        return Ok(Err(execution_binding_mismatch("parent.graphId")?));
    }
    if parent_binding.node_id != parent.node_id {
        return Ok(Err(execution_binding_mismatch("parent.nodeId")?));
    }
    if parent_binding.attempt_id != parent.attempt_id {
        return Ok(Err(execution_binding_mismatch("parent.attemptId")?));
    }
    Ok(Ok(()))
}

/// Test-only failpoint fired immediately after the advisory pre-gate parent
/// correlation succeeds for a child binding (issue #728 BLOCKER 1, final
/// review). Compiles to a genuine no-op in every non-test build — see the
/// `#[cfg(not(test))]` sibling below — so it costs nothing and changes
/// nothing outside `cargo test`. Deterministic concurrency tests install a
/// hook (via `tests::ParentCorrelationFailpointGuard`) that performs a real
/// concurrent write, such as sacrificing the just-validated parent through a
/// second connection, at exactly this point: the window between the initial
/// (pre-gate) validation and the final (in-transaction) insertion. This lets
/// a test prove the in-transaction revalidation below — not this advisory
/// check — is what actually protects the insert, without any sleep or
/// timing guess.
#[cfg(test)]
pub(super) fn parent_correlation_advisory_check_completed_failpoint() {
    tests::PARENT_CORRELATION_FAILPOINT.with(|hook| {
        if let Some(callback) = hook.borrow_mut().as_mut() {
            callback();
        }
    });
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn parent_correlation_advisory_check_completed_failpoint() {}

#[cfg(test)]
/// Runs a one-shot callback after a real maintenance writer is acquired and
/// before the authoritative SQLite transaction begins.
pub(super) fn adopted_launch_maintenance_acquired_test_hook() {
    let callback =
        tests::ADOPTED_LAUNCH_MAINTENANCE_ACQUIRED_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(test)]
pub(super) fn adopted_input_before_gate_test_hook() {
    let callback = tests::ADOPTED_INPUT_BEFORE_GATE_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn adopted_input_before_gate_test_hook() {}

#[cfg(test)]
pub(super) fn adopted_input_precommit_test_hook() {
    let callback = tests::ADOPTED_INPUT_PRECOMMIT_HOOK.with(|hook| hook.borrow_mut().take());
    if let Some(callback) = callback {
        callback();
    }
}

#[cfg(not(test))]
#[inline(always)]
pub(super) fn adopted_input_precommit_test_hook() {}

/// A bound-mutation proof failure (issue #728 Task 4, §4). Distinct from
/// [`crate::execution_binding::ValidationError`] because an absent
/// `executionBinding` field, or one missing a required member, must map to
/// `400 execution_binding_required` here — not the shape-focused
/// `execution_binding_invalid` that `execution_binding::parse` normally
/// reports for a `Missing` field when parsing a launch-time binding.
#[derive(Debug)]
pub(super) enum BoundProofError {
    /// `executionBinding` is entirely absent, or present but missing one or
    /// more required members (root or `parent`).
    Required { path: &'static str },
    /// `executionBinding` is present and complete but fails shape/syntax
    /// (`Invalid`) or names an unsupported contract (`Unsupported`).
    Validation(crate::execution_binding::ValidationError),
    /// `executionBinding` parses and validates but does not exactly match
    /// the session's stored binding at `path`.
    Mismatch { path: &'static str },
}

/// Parses and shape-validates the `executionBinding` proof carried by a
/// bound-mutation request, independent of any stored session binding. This
/// is the structural half of `require_bound_proof` — closed shape,
/// contract, and per-field syntax only — factored out so routes that must
/// validate O2 shape *before* deciding whether a target session is bound
/// (issue #728 Task 6, §4) can run it without a `stored` binding to compare
/// against. See `BoundProofError` for how parse outcomes map onto the O2
/// error taxonomy.
pub(super) fn parse_execution_binding_proof(
    payload: &Value,
) -> std::result::Result<crate::execution_binding::ExecutionBinding, BoundProofError> {
    let Some(value) = payload.get("executionBinding") else {
        return Err(BoundProofError::Required {
            path: "executionBinding",
        });
    };
    crate::execution_binding::parse(value).map_err(|error| match error {
        crate::execution_binding::ValidationError::Missing { path } => {
            BoundProofError::Required { path }
        }
        other => BoundProofError::Validation(other),
    })
}

/// Parses and exact-matches the `executionBinding` proof required by a
/// bound input/kill request against the session's `stored` binding. See
/// `BoundProofError` for how parse outcomes map onto the O2 error taxonomy.
pub(super) fn require_bound_proof(
    payload: &Value,
    stored: &crate::execution_binding::ExecutionBinding,
) -> std::result::Result<crate::execution_binding::ExecutionBinding, BoundProofError> {
    let supplied = parse_execution_binding_proof(payload)?;
    if let Some(path) = stored.first_mismatch_path(&supplied) {
        return Err(BoundProofError::Mismatch { path });
    }
    Ok(supplied)
}

/// Maps a [`BoundProofError`] onto its O2 response, per §7: absent/incomplete
/// proof is `400 execution_binding_required`; malformed shape or unsupported
/// contract reuse [`execution_binding_error`]; an exact mismatch is
/// `409 execution_binding_mismatch` naming only the mismatched field path.
pub(super) fn bound_proof_error_response(error: BoundProofError) -> Result<ApiResponse> {
    match error {
        BoundProofError::Required { path } => api_error(
            400,
            "execution_binding_required",
            "Bound operation requires a complete executionBinding.",
            Some(json!({ "fields": [path] })),
        ),
        BoundProofError::Validation(error) => execution_binding_error(error),
        BoundProofError::Mismatch { path } => execution_binding_mismatch(path),
    }
}

/// The raw, byte-exact presence/value of the top-level `callerFamiliarId`
/// launch field, read directly from the JSON payload rather than through
/// `SessionLaunch.caller_familiar_id` (which trims and collapses an
/// empty/whitespace-only value into `None` for its unrelated legacy
/// unbound-launch display purpose). Bound-launch validation (§2.4, §3.1)
/// must never trim, case-fold, or otherwise normalize this field: a present
/// `null`, non-string, empty, or whitespace-padded value is a distinct
/// syntax failure, not an absent field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawCallerFamiliarId<'a> {
    /// The `callerFamiliarId` key is entirely absent from the payload.
    Absent,
    /// The key is present with an exact, non-empty, unpadded string value.
    Present(&'a str),
    /// The key is present but its value is `null`, not a string, empty, or
    /// carries leading/trailing whitespace (including whitespace-only).
    Invalid,
}

impl<'a> RawCallerFamiliarId<'a> {
    /// The exact byte value when present and valid; `None` otherwise.
    fn as_str(self) -> Option<&'a str> {
        match self {
            RawCallerFamiliarId::Present(id) => Some(id),
            RawCallerFamiliarId::Absent | RawCallerFamiliarId::Invalid => None,
        }
    }
}

/// Reads `callerFamiliarId` directly from the raw request payload with no
/// normalization, per §3.1.
pub(super) fn raw_caller_familiar_id(payload: &Value) -> RawCallerFamiliarId<'_> {
    match payload.get("callerFamiliarId") {
        None => RawCallerFamiliarId::Absent,
        Some(Value::String(id)) if !id.is_empty() && id.trim() == id.as_str() => {
            RawCallerFamiliarId::Present(id.as_str())
        }
        Some(_) => RawCallerFamiliarId::Invalid,
    }
}

/// Reads the raw, byte-exact top-level `familiarId` launch field directly
/// from the request payload, with no normalization applied — unlike
/// `SessionLaunch.familiar_id`, which trims and collapses an empty/
/// whitespace-only value to `None` for its legacy unbound-launch
/// resolution purpose (and must keep doing so unchanged for unbound
/// launches). A bound launch (§2.4, §3.1) compares this raw value against
/// that trimmed one to reject any value that only matches after
/// normalization. Returns `None` when the key is absent or is not a JSON
/// string.
pub(super) fn raw_top_level_familiar_id(payload: &Value) -> Option<&str> {
    payload.get("familiarId").and_then(Value::as_str)
}

/// Enforces the root/child cross-field rule (§2.4): a root binding requires
/// `parent`, `delegationDigest`, and `callerFamiliarId` to be entirely
/// absent; a child binding requires all three to be present. Any other
/// combination is inconsistent. `callerFamiliarId` lives outside the parsed
/// `executionBinding` object (it is a top-level launch field), so this
/// cross-field check stays at the route level rather than inside
/// `execution_binding::parse`. Returns the single field path responsible for
/// the inconsistency on failure.
///
/// A raw `callerFamiliarId` that is present but invalid (`null`, non-string,
/// empty, or whitespace-padded) always fails at `callerFamiliarId`,
/// independent of `parent`/`delegationDigest`: it must never be collapsed
/// into "absent", which would otherwise let a malformed value silently
/// validate as a root binding (§3.1).
pub(super) fn validate_binding_relationship(
    binding: &crate::execution_binding::ExecutionBinding,
    caller_familiar_id: RawCallerFamiliarId<'_>,
) -> std::result::Result<(), &'static str> {
    if caller_familiar_id == RawCallerFamiliarId::Invalid {
        return Err("callerFamiliarId");
    }
    match (
        &binding.parent,
        &binding.delegation_digest,
        caller_familiar_id.as_str(),
    ) {
        (None, None, None) => Ok(()),
        (Some(_), Some(_), Some(_)) => Ok(()),
        (None, _, _) => Err("executionBinding.parent"),
        (Some(_), None, _) => Err("executionBinding.delegationDigest"),
        (Some(_), Some(_), None) => Err("callerFamiliarId"),
    }
}

pub(super) const MAX_EXTERNAL_SESSION_LABELS: usize = 16;
pub(super) const MAX_EXTERNAL_SESSION_LABEL_BYTES: usize = 64;

pub(super) fn external_session_labels(payload: &Value) -> Result<Vec<String>> {
    let Some(value) = payload.get("labels") else {
        return Ok(Vec::new());
    };
    let labels = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("labels must be an array"))?;
    if labels.len() > MAX_EXTERNAL_SESSION_LABELS {
        anyhow::bail!("labels must contain at most {MAX_EXTERNAL_SESSION_LABELS} entries");
    }

    let mut parsed = Vec::with_capacity(labels.len());
    let mut seen = HashSet::with_capacity(labels.len());
    for value in labels {
        let label = value
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("every label must be a string"))?;
        if label.is_empty() || label.len() > MAX_EXTERNAL_SESSION_LABEL_BYTES {
            anyhow::bail!(
                "every label must contain 1 to {MAX_EXTERNAL_SESSION_LABEL_BYTES} ASCII bytes"
            );
        }
        if !label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
        {
            anyhow::bail!("labels may contain only ASCII alphanumeric characters or . _ : -");
        }
        if !seen.insert(label) {
            anyhow::bail!("labels must not contain duplicates");
        }
        parsed.push(label.to_string());
    }
    Ok(parsed)
}

pub(super) fn register_external_session(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if payload.get("requestAdoption").is_some() {
        return request_adoption_invalid("requestAdoption");
    }
    // Task 3 (#728, §6): reject any executionBinding at all, before reading
    // any registration field. Coven does not supervise an externally
    // registered runtime and cannot honor bound-operation guarantees for it.
    if payload.get("executionBinding").is_some() {
        return api_error(
            400,
            "execution_binding_invalid",
            "External sessions cannot carry execution bindings.",
            Some(json!({ "fields": ["executionBinding"] })),
        );
    }
    let id = match required_string(&payload, "id") {
        Ok(id) => id,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let project_root = match required_string(&payload, "projectRoot") {
        Ok(r) => r,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let harness = match required_string(&payload, "harness") {
        Ok(h) => h,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let labels = match external_session_labels(&payload) {
        Ok(labels) => labels,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("External session")
        .to_string();
    let transcript_path = payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .map(str::to_string);
    let now = current_timestamp();
    let record = store::SessionRecord {
        id,
        project_root,
        harness,
        title,
        status: "running".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels,
        visibility: "private".to_string(),
        external: true,
        transcript_path,
    };
    let path = store_path(coven_home);
    match runtime.registration_writer() {
        Some(writer) => {
            writer.with_connection(&path, |conn| persist_external_session(conn, record))
        }
        None => persist_external_session(&store::open_store(&path)?, record),
    }
}

pub(super) fn persist_external_session(
    conn: &rusqlite::Connection,
    record: store::SessionRecord,
) -> Result<ApiResponse> {
    // Idempotent: if a row with this id already exists, return 200 with the
    // existing record rather than failing.
    let inserted =
        match crate::dispatch::or_reserved(store::insert_session_if_absent(conn, &record))? {
            Ok(inserted) => inserted,
            Err(response) => return Ok(response),
        };
    let status = if inserted { 201 } else { 200 };
    // Re-read so the response always reflects the persisted row.
    let persisted =
        store::get_session(conn, &record.id)?.context("registered session missing after commit")?;
    // If the insert was skipped (inserted == false) and the existing row is
    // NOT external, a daemon-managed session already holds this id — reject
    // rather than silently aliasing it.
    if !inserted && !persisted.external {
        return api_error(
            409,
            "session_id_conflict",
            "A daemon-managed session with this id already exists.",
            Some(json!({ "sessionId": &persisted.id })),
        );
    }
    json_response(status, &persisted)
}

pub(super) fn complete_external_session(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let payload: Value = body
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    let exit_code: Option<i32> = payload
        .get("exitCode")
        .and_then(Value::as_i64)
        .map(|c| c as i32);
    let status = match exit_code {
        Some(code) if code != 0 => "failed",
        _ => "completed",
    };
    with_write_store(pool, coven_home, |conn| {
        match store::get_session(conn, session_id)? {
            None => api_error(
                404,
                "session_not_found",
                "Session was not found.",
                Some(json!({ "sessionId": session_id })),
            ),
            Some(session) if !session.external => api_error(
                422,
                "not_external_session",
                "POST /sessions/<id>/complete is only valid for externally-registered sessions. Use POST /sessions/<id>/kill for daemon-managed sessions.",
                Some(json!({ "sessionId": session_id })),
            ),
            Some(_) => {
                store::update_session_status(
                    conn,
                    session_id,
                    status,
                    exit_code,
                    &current_timestamp(),
                )?;
                crate::coven_calls::settle_session_or_warn(coven_home, conn, session_id, None);
                let updated = store::get_session(conn, session_id)?.expect("session vanished");
                json_response(200, &updated)
            }
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct HandoffClaimRequest {
    pub(super) expected_generation: i64,
    pub(super) claimant: String,
    pub(super) idempotency_key: String,
    pub(super) destination_workspace: WorkspaceSnapshot,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct HandoffAcknowledgementRequest {
    pub(super) claimant: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct HandoffContinuationRequest {
    pub(super) destination: String,
}

pub(super) fn emit_handoff(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let packet: HandoffPacketV1 = match serde_json::from_value(payload) {
        Ok(packet) => packet,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if let Err(error) = packet.validate(session_id) {
        return handoff_error(error, session_id);
    }
    let packet = match packet.redacted() {
        Ok(packet) => packet,
        Err(error) => return handoff_error(error, session_id),
    };
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    let workspace = WorkspaceSnapshot::capture(Path::new(&session.project_root));
    let now = current_timestamp();
    let record = store::create_handoff(
        &mut conn,
        &format!("handoff_{}", Uuid::new_v4()),
        session_id,
        &serde_json::to_string(&packet)?,
        &serde_json::to_string(&workspace)?,
        &now,
    )?;
    json_response(
        201,
        &json!({
            "eventCursor": record.event_cursor,
            "handoff": record,
            "packet": packet,
            "workspace": workspace,
        }),
    )
}

pub(super) fn list_session_handoffs(
    coven_home: &Path,
    session_id: &str,
    query: &str,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let handoffs = with_read_store(pool, coven_home, |conn| {
        if store::get_session(conn, session_id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store::list_handoffs(conn, session_id)?))
    })?;
    let Some(mut handoffs) = handoffs else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    if query_param(query, "latest") == Some("true") {
        handoffs = handoffs.into_iter().rev().take(1).collect();
    }
    json_response(200, &json!({ "handoffs": handoffs }))
}

pub(super) fn claim_session_handoff(
    coven_home: &Path,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/claim") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffClaimRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if request.claimant.trim().is_empty() || request.idempotency_key.trim().is_empty() {
        return api_error(
            400,
            "invalid_request",
            "claimant and idempotencyKey must be non-empty.",
            None,
        );
    }
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(404, "session_not_found", "Session was not found.", None);
    };
    let source_workspace: WorkspaceSnapshot = serde_json::from_str(&handoff.workspace_json)
        .context("stored handoff workspace snapshot is invalid")?;
    let current_workspace = WorkspaceSnapshot::capture(Path::new(&session.project_root));
    if !source_workspace.compatible_with(&current_workspace)
        || !source_workspace.compatible_with(&request.destination_workspace)
    {
        return api_error(
            409,
            "workspace_diverged",
            "Source or destination workspace does not match the handoff snapshot.",
            Some(json!({ "handoffId": handoff_id, "generation": handoff.generation })),
        );
    }
    let claimed = match store::claim_handoff(
        &mut conn,
        handoff_id,
        request.expected_generation,
        &request.claimant,
        &request.idempotency_key,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    json_response(
        200,
        &json!({ "handoff": claimed, "sourceInputFenced": true }),
    )
}

pub(super) fn acknowledge_session_handoff(
    coven_home: &Path,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/ack") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffAcknowledgementRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let acknowledged = match store::acknowledge_handoff(
        &mut conn,
        handoff_id,
        &request.claimant,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    json_response(200, &json!({ "handoff": acknowledged }))
}

pub(super) fn import_handoff_continuation(
    coven_home: &Path,
    path: &str,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some((session_id, handoff_id)) = handoff_route_parts(path, "/continuations") else {
        return api_error(404, "not_found", "Route not found.", None);
    };
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    let request: HandoffContinuationRequest = match serde_json::from_value(payload) {
        Ok(request) => request,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    if request.destination.trim().is_empty() {
        return api_error(
            400,
            "invalid_request",
            "destination must be non-empty.",
            None,
        );
    }
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(handoff) = store::get_handoff(&conn, handoff_id)? else {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    };
    if handoff.session_id != session_id {
        return api_error(404, "handoff_not_found", "Handoff was not found.", None);
    }
    let already_imported = handoff.state == "continued";
    let packet: HandoffPacketV1 =
        serde_json::from_str(&handoff.packet_json).context("stored handoff packet is invalid")?;
    let continuation = match store::create_handoff_continuation(
        &mut conn,
        &format!("continuation_{}", Uuid::new_v4()),
        handoff_id,
        &request.destination,
        &current_timestamp(),
    ) {
        Ok(record) => record,
        Err(error) => return handoff_error(error, session_id),
    };
    let prompt = packet.continuation_prompt()?;
    if !already_imported {
        insert_event(
            &conn,
            coven_home,
            session_id,
            "handoff.continuation_imported",
            json!({ "handoffId": handoff_id, "generation": handoff.generation, "continuationId": continuation.id }),
        )?;
    }
    json_response(
        201,
        &json!({
            "continuation": continuation,
            "packet": packet,
            "prompt": prompt,
            "provenance": { "sourceSessionId": session_id, "handoffId": handoff_id, "generation": handoff.generation },
        }),
    )
}

pub(super) fn handoff_route_parts<'a>(path: &'a str, suffix: &str) -> Option<(&'a str, &'a str)> {
    let rest = path.strip_prefix("/sessions/")?.strip_suffix(suffix)?;
    let (session_id, handoff_id) = rest.split_once("/handoffs/")?;
    (!session_id.is_empty() && !handoff_id.is_empty()).then_some((session_id, handoff_id))
}

pub(super) fn handoff_error(error: anyhow::Error, session_id: &str) -> Result<ApiResponse> {
    let message = error.to_string();
    let (status, code, copy) = if message == "too_large" {
        (
            413,
            "handoff_too_large",
            "Handoff packet exceeds the 64 KiB limit.",
        )
    } else if message.starts_with("schema_mismatch") {
        (
            400,
            "handoff_schema_mismatch",
            "Handoff packet schema is not supported.",
        )
    } else if message.starts_with("missing_field") {
        (
            400,
            "handoff_missing_field",
            "Handoff packet has a required empty field.",
        )
    } else if message == "session_mismatch" {
        (
            422,
            "handoff_session_mismatch",
            "Handoff packet belongs to another session.",
        )
    } else if message == "stale_generation" {
        (
            409,
            "handoff_stale_generation",
            "Handoff generation is stale.",
        )
    } else if message == "handoff_already_claimed" {
        (
            409,
            "handoff_already_claimed",
            "Handoff was already claimed by another destination.",
        )
    } else if message == "source_input_in_flight" {
        (
            409,
            "source_input_in_flight",
            "Source input is still in flight; retry the takeover.",
        )
    } else if message == "transcript_diverged" {
        (
            409,
            "transcript_diverged",
            "Source transcript changed after the handoff snapshot.",
        )
    } else if message == "claimant_mismatch" {
        (
            409,
            "handoff_claimant_mismatch",
            "Only the claimant may acknowledge this handoff.",
        )
    } else if message == "source_acknowledgement_required" {
        (
            409,
            "source_acknowledgement_required",
            "Source acknowledgement is required before continuation import.",
        )
    } else {
        (
            409,
            "handoff_state_conflict",
            "Handoff state does not permit this operation.",
        )
    };
    api_error(status, code, copy, Some(json!({ "sessionId": session_id })))
}

pub(super) fn session_launch_from_payload(payload: &Value) -> Result<SessionLaunch> {
    let project_root = required_string(payload, "projectRoot")?;
    let cwd = payload.get("cwd").and_then(Value::as_str);
    let paths = session_launch::resolve_launch_paths(Path::new(&project_root), cwd.map(Path::new))
        .map_err(|error| match error {
            session_launch::LaunchPathError::ProjectRoot(error) => {
                error.context("failed to resolve projectRoot")
            }
            session_launch::LaunchPathError::Cwd(error) => error,
        })?;
    let harness = required_string(payload, "harness")?;
    // Validate against the supported harness set up-front (client error)
    // instead of letting the runtime's arg builder surface it later as a
    // 500. Bonus: rejecting here means we never insert a session row for
    // a launch that can't possibly succeed. Availability is deliberately
    // not required (HarnessCheck::Configured): a configured-but-missing
    // binary is surfaced by the runtime as a structured launch failure.
    session_launch::validate_harness(&harness, session_launch::HarnessCheck::Configured)?;
    let launch_mode = launch_mode_from_payload(payload)?;
    let mut launch_policy = launch_policy_from_payload(payload, &harness, launch_mode)?;
    if let Some(value) = payload.get("writeScope") {
        anyhow::ensure!(
            launch_policy.is_none(),
            "writeScope cannot be combined with launchPolicy"
        );
        anyhow::ensure!(
            harness == "claude" && launch_mode == HarnessLaunchMode::Stream,
            "writeScope requires a Claude streamed launch"
        );
        launch_policy = Some(LaunchPolicy::ClaudeScopedWrite(
            crate::claude_write_scope::ClaudeWriteScope::from_value(value.clone(), &paths.cwd)?,
        ));
    }
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(ToOwned::to_owned);
    let prompt = required_string(payload, "prompt")?;
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(&prompt)
        .to_string();

    let conversation = conversation_from_payload(payload)?;
    let conversation_id = payload
        .get("conversationId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);
    let familiar_id = payload
        .get("familiarId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);
    let caller_familiar_id = payload
        .get("callerFamiliarId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToOwned::to_owned);

    let stream_text = match payload.get("streamText") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => {
            anyhow::ensure!(
                launch_mode == HarnessLaunchMode::Stream
                    && (harness == "claude"
                        || (harness == "agy"
                            && matches!(
                                launch_policy,
                                Some(
                                    LaunchPolicy::EnforcedPermission(
                                        crate::harness::Permission::ReadOnly
                                    ) | LaunchPolicy::AntigravityEditTurn
                                )
                            ))),
                "streamText requires a Claude or policy-enforced Antigravity stream"
            );
            true
        }
        _ => anyhow::bail!("streamText must be a boolean"),
    };
    if matches!(launch_policy, Some(LaunchPolicy::AntigravityEditTurn)) {
        anyhow::ensure!(
            stream_text
                && paths.cwd == paths.project_root
                && paths.cwd.parent().is_some()
                && !prompt.trim().is_empty()
                && conversation.is_none()
                && conversation_id.is_none()
                && familiar_id.is_none()
                && caller_familiar_id.is_none(),
            "Antigravity edits require one fresh project prompt"
        );
    }
    Ok(SessionLaunch {
        stream_text,
        id: Uuid::new_v4().to_string(),
        project_root: paths.project_root.to_string_lossy().into_owned(),
        cwd: paths.cwd.to_string_lossy().into_owned(),
        harness,
        model,
        launch_mode,
        launch_policy,
        prompt,
        title,
        conversation,
        conversation_id,
        familiar_id,
        caller_familiar_id,
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct LaunchPolicyPayload {
    pub(super) approval: String,
    pub(super) sandbox: String,
    #[serde(default)]
    pub(super) add_dirs: Vec<String>,
}

pub(super) fn launch_policy_from_payload(
    payload: &Value,
    harness: &str,
    launch_mode: HarnessLaunchMode,
) -> Result<Option<LaunchPolicy>> {
    let Some(value) = payload.get("launchPolicy") else {
        return Ok(None);
    };
    // Older daemons reject this policy rather than silently launching agy
    // with its broader defaults. Only local owner IPC accepts launchPolicy.
    if harness == "agy" {
        if launch_mode == HarnessLaunchMode::Stream
            && value == &json!({"sandbox":"accept-edits","approval":"one-turn"})
        {
            return Ok(Some(LaunchPolicy::AntigravityEditTurn));
        }
        anyhow::ensure!(
            launch_mode == HarnessLaunchMode::Stream
                && value == &json!({"sandbox":"read-only","approval":"never"}),
            "Antigravity chat requires an exact read-only or one-turn edit policy"
        );
        return Ok(Some(LaunchPolicy::EnforcedPermission(
            crate::harness::Permission::ReadOnly,
        )));
    }
    let requested: LaunchPolicyPayload = serde_json::from_value(value.clone()).context(
        "launchPolicy must be an object with approval, sandbox, and optional addDirs fields",
    )?;
    anyhow::ensure!(
        requested.approval == "never",
        "launchPolicy.approval must be exactly `never`"
    );
    anyhow::ensure!(
        requested.sandbox == "workspace-write",
        "launchPolicy.sandbox must be exactly `workspace-write`"
    );
    anyhow::ensure!(
        harness == "codex" && launch_mode == HarnessLaunchMode::NonInteractive,
        "launchPolicy is supported only for Codex nonInteractive launches"
    );

    let mut seen = HashSet::new();
    let mut add_dirs = Vec::with_capacity(requested.add_dirs.len());
    for (index, raw_dir) in requested.add_dirs.into_iter().enumerate() {
        anyhow::ensure!(
            !raw_dir.is_empty() && raw_dir.trim() == raw_dir,
            "launchPolicy.addDirs[{index}] must be a non-empty path without surrounding whitespace"
        );
        let requested_path = Path::new(&raw_dir);
        anyhow::ensure!(
            requested_path.is_absolute(),
            "launchPolicy.addDirs[{index}] must be an absolute path"
        );
        let resolved = project::canonical_project_root(requested_path).with_context(|| {
            format!("launchPolicy.addDirs[{index}] must resolve to an existing directory")
        })?;
        anyhow::ensure!(
            resolved.is_dir(),
            "launchPolicy.addDirs[{index}] must resolve to an existing directory"
        );
        if seen.insert(resolved.clone()) {
            add_dirs.push(resolved.to_string_lossy().into_owned());
        }
    }

    Ok(Some(LaunchPolicy::unattended_workspace_write(add_dirs)))
}

pub(super) fn launch_mode_from_payload(payload: &Value) -> Result<HarnessLaunchMode> {
    match payload.get("launchMode").and_then(Value::as_str) {
        Some("interactive") | None => Ok(HarnessLaunchMode::Interactive),
        Some("nonInteractive") => Ok(HarnessLaunchMode::NonInteractive),
        Some("stream") => Ok(HarnessLaunchMode::Stream),
        Some(other) => anyhow::bail!(
            "launchMode must be `interactive`, `nonInteractive`, or `stream`, got `{other}`"
        ),
    }
}

pub(super) fn conversation_from_payload(payload: &Value) -> Result<Option<ConversationHint>> {
    let Some(value) = payload.get("conversation") else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let object = value
        .as_object()
        .context("conversation must be an object with `mode` and `id` fields")?;
    let mode = object
        .get("mode")
        .and_then(Value::as_str)
        .context("conversation.mode is required and must be `init` or `resume`")?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .context("conversation.id is required and must be a non-empty string")?
        .to_string();
    // The id is forwarded verbatim as the value of the harness CLI's
    // `--session-id`/`--resume`/`resume` argument. Restrict it to an unambiguous,
    // shell-safe charset so untrusted text can never inject extra arguments or —
    // on Windows, where a `.cmd` shim re-parses the command line through cmd.exe —
    // shell metacharacters. UUIDs and opaque slugs pass; whitespace and
    // metacharacters (& | < > ^ % " $ etc.) do not.
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        anyhow::bail!("conversation.id must contain only letters, digits, '-', '_', or '.'");
    }
    match mode {
        "init" => Ok(Some(ConversationHint::Init { id })),
        "resume" => Ok(Some(ConversationHint::Resume { id })),
        other => anyhow::bail!("conversation.mode must be `init` or `resume`, got `{other}`"),
    }
}

pub(super) fn required_string(payload: &Value, field: &str) -> Result<String> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .with_context(|| format!("request body requires string field `{field}`"))
}

pub(super) fn adopted_input_response(status: u16, replayed: bool) -> Result<ApiResponse> {
    json_response(
        status,
        &json!({
            "adopted": true,
            "replayed": replayed,
            "delivery": "not_asserted",
        }),
    )
}

pub(super) fn adopted_input_resolution(
    conn: &rusqlite::Connection,
    session_id: &str,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    match store::resolve_input_adoption_with_authority(
        conn,
        session_id,
        adoption,
        binding,
        expected_authority_id,
    )? {
        store::AdoptionResolution::Absent => Ok(None),
        store::AdoptionResolution::Fenced => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )?))
        }
        store::AdoptionResolution::AuthorityLost => {
            Ok(Some(crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )?))
        }
        store::AdoptionResolution::Replay { .. } => Ok(Some(adopted_input_response(200, true)?)),
        store::AdoptionResolution::Conflict { field } => Ok(Some(adoption_conflict(field)?)),
    }
}

pub(super) fn adopted_input_read_resolution(
    conn: &mut rusqlite::Connection,
    session_id: &str,
    adoption: &crate::request_adoption::RequestAdoption,
    binding: &crate::execution_binding::ExecutionBinding,
    expected_authority_id: Option<&str>,
) -> Result<Option<ApiResponse>> {
    let transaction = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Deferred)?;
    let resolution = adopted_input_resolution(
        &transaction,
        session_id,
        adoption,
        binding,
        expected_authority_id,
    );
    transaction
        .rollback()
        .context("failed to close adopted input read transaction")?;
    resolution
}

pub(super) fn session_handoff_active_response(session_id: &str) -> Result<ApiResponse> {
    api_error(
        409,
        "session_handoff_active",
        "Session input is fenced by a committed handoff takeover.",
        Some(json!({ "sessionId": session_id })),
    )
}

pub(super) fn acquire_input_adoption_gate(
    coven_home: &Path,
    request_key: &str,
) -> Result<crate::adoption_gate::AdoptionGate> {
    // Serialize only same-home/key acquisition inside this process so two
    // first-open contenders cannot race lock-file creation. The OS-backed gate
    // remains the cross-process authority and is held after this guard drops.
    type ProcessGate = std::sync::Weak<Mutex<()>>;
    type ProcessGateKey = (PathBuf, String);
    static PROCESS_GATES: OnceLock<Mutex<BTreeMap<ProcessGateKey, ProcessGate>>> = OnceLock::new();
    let digest = Sha256::digest(request_key.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let process_gate_key = (coven_home.to_path_buf(), digest);
    let process_gate = {
        let process_gates = PROCESS_GATES.get_or_init(|| Mutex::new(BTreeMap::new()));
        let mut gates = process_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        gates.retain(|_, gate| gate.strong_count() > 0);
        match gates.get(&process_gate_key).and_then(ProcessGate::upgrade) {
            Some(gate) => gate,
            None => {
                let gate = std::sync::Arc::new(Mutex::new(()));
                gates.insert(process_gate_key, std::sync::Arc::downgrade(&gate));
                gate
            }
        }
    };
    let _process_guard = process_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    crate::adoption_gate::AdoptionGate::acquire(coven_home, request_key, None)
}

pub(crate) fn record_adopted_input(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
    expected_authority_id: Option<&str>,
    deadline: Option<std::time::Instant>,
) -> Result<ApiResponse> {
    let mut conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };

    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => return api_error(400, "invalid_request", &error.to_string(), None),
    };
    // Adopted-input structural precedence (issue #728 Task 6, §4): O2 shape,
    // then O3 shape, then `data`, all run before any relationship/admission
    // check (bound vs. unbound target, exact O2 proof comparison). This
    // must hold regardless of whether the target session turns out to be
    // bound or unbound — an unbound target's malformed O2/O3/data still
    // fails closed on the structural error, not the relationship error, so
    // no runtime/store/gate work happens on a structurally invalid request.
    let supplied_binding = match parse_execution_binding_proof(&payload) {
        Ok(binding) => binding,
        Err(error) => return bound_proof_error_response(error),
    };
    let Some(adoption_value) = payload.get("requestAdoption") else {
        return request_adoption_required();
    };
    let adoption = match crate::request_adoption::parse(adoption_value) {
        Ok(adoption) => adoption,
        Err(error) => return request_adoption_error(error),
    };
    let Some(data) = payload.get("data").and_then(Value::as_str) else {
        return api_error(
            400,
            "invalid_request",
            "input payload requires string field `data`",
            None,
        );
    };
    let action_payload = json!({ "data": data });

    // Relationship/admission (§4, step 4): only a structurally valid O2 +
    // O3 + `data` request reaches this point. An unbound target is always
    // an invalid adoption location, named at `executionBinding` exactly as
    // before; a bound target must exact-match the stored proof.
    let Some(stored_binding) = session.execution_binding.as_ref() else {
        return request_adoption_invalid("executionBinding");
    };
    if let Some(path) = stored_binding.first_mismatch_path(&supplied_binding) {
        return execution_binding_mismatch(path);
    }

    if let Some(response) = adopted_input_read_resolution(
        &mut conn,
        session_id,
        &adoption,
        &supplied_binding,
        expected_authority_id,
    )? {
        return Ok(response);
    }

    adopted_input_before_gate_test_hook();
    let adoption_gate = if let Some(deadline) = deadline {
        crate::adoption_gate::AdoptionGate::acquire_until(coven_home, &adoption.key, None, deadline)
            .map_err(|error| match error {
                crate::adoption_gate::GateAcquireError::Busy => {
                    crate::adoption_resolution::ResolutionError::Busy
                }
                crate::adoption_gate::GateAcquireError::Io => {
                    crate::adoption_resolution::ResolutionError::Store
                }
            })?
    } else {
        acquire_input_adoption_gate(coven_home, &adoption.key)?
    };
    if let Some(response) = adopted_input_read_resolution(
        &mut conn,
        session_id,
        &adoption,
        &supplied_binding,
        expected_authority_id,
    )? {
        return Ok(response);
    }

    if let Err(error) = supplied_binding.validate_not_expired(UtcTime::now()) {
        return execution_binding_error(error);
    }
    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    match runtime.can_record_session_event(session_id, "input", &action_payload) {
        Some(Ok(true)) | None => {}
        Some(Ok(false)) => {
            return api_error(
                413,
                "input_too_large",
                "Input payload exceeds the daemon event writer capacity.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        Some(Err(_)) => {
            return api_error(
                500,
                "event_preflight_failed",
                "Input event capacity could not be checked.",
                None,
            );
        }
    }
    if store::session_input_handoff_fenced(&conn, session_id)? {
        return session_handoff_active_response(session_id);
    }
    adopted_input_precommit_test_hook();

    if let Some(deadline) = deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Busy,
            );
        }
        conn.busy_timeout(remaining.min(std::time::Duration::from_secs(5)))?;
    }
    let committed = if let Some(expected) = expected_authority_id {
        store::acquire_session_input_lease_and_adopt_with_authority(
            &mut conn,
            session_id,
            &adoption,
            &supplied_binding,
            &current_timestamp(),
            Some(expected),
        )?
    } else {
        store::acquire_session_input_lease_and_adopt(
            &mut conn,
            session_id,
            &adoption,
            &supplied_binding,
            &current_timestamp(),
        )?
    };
    let (adoption_id, lease_id) = match committed {
        store::InputAdoptionResult::Adopted {
            adoption_id,
            lease_id,
        } => (adoption_id, lease_id),
        store::InputAdoptionResult::Fenced => {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::Fenced,
            )
        }
        store::InputAdoptionResult::AuthorityLost => {
            return crate::adoption_resolution::api::error_response(
                crate::adoption_resolution::ResolutionError::AuthorityLost,
            )
        }
        store::InputAdoptionResult::Replay => return adopted_input_response(200, true),
        store::InputAdoptionResult::Conflict => {
            return adoption_conflict("requestAdoption.key");
        }
        store::InputAdoptionResult::NotLive => return session_not_live_response(session_id),
        store::InputAdoptionResult::HandoffFenced => {
            return session_handoff_active_response(session_id);
        }
    };
    drop(adoption_gate);

    let mut action = || {
        runtime
            .send_input(session_id, &action_payload)
            .map_err(SessionEventBoundaryError::Runtime)
    };
    let boundary = perform_direct_session_event(
        runtime,
        &conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "input",
            payload: action_payload.clone(),
            request_adoption_id: Some(&adoption_id),
        },
        &mut action,
    );
    let release = store::release_session_input_lease(&conn, &lease_id);

    match boundary {
        Ok(()) => match release {
            Ok(()) => adopted_input_response(202, false),
            Err(_) => post_adoption_error(
                500,
                "input_lease_release_failed",
                "Session input lease could not be released after adoption.",
            ),
        },
        Err(SessionEventBoundaryError::Runtime(error)) => {
            let (status, code, message) = if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                (
                    409,
                    "session_not_live",
                    "Session runtime was not live after input adoption.",
                )
            } else {
                (
                    500,
                    "send_input_failed",
                    "Session runtime input failed after adoption.",
                )
            };
            post_adoption_error(status, code, message)
        }
        Err(SessionEventBoundaryError::Coordination(_)) => post_adoption_error(
            500,
            "input_coordination_failed",
            "Session input coordination failed after adoption.",
        ),
        Err(SessionEventBoundaryError::Persistence(_)) => post_adoption_error(
            500,
            "event_persistence_failed",
            "Session input event persistence failed after adoption.",
        ),
    }
}

pub(crate) fn record_input(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let writer = runtime.registration_writer();
    let mut input = store::registration::InputConnection::open(&store_path(coven_home), writer)?;
    let conn = &mut input.conn;
    let Some(session) = store::get_session(conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };
    // Same structured-error pattern as `launch_session`: malformed JSON
    // or runtime send failures must NOT propagate to the accept loop
    // (that crashes the daemon process). Parse errors → 400; runtime
    // errors → 500 except for "not live" which is the dedicated 409.
    let parse_error_response = |error: anyhow::Error| {
        api_error(
            400,
            "invalid_request",
            &error.to_string(),
            Some(json!({ "sessionId": session_id })),
        )
    };

    let payload = if let Some(stored_binding) = session.execution_binding.as_ref() {
        // Bound precedence (issue #728 Task 4, §4.2): session lookup, body
        // parse, then complete exact-match proof all run before O3 rejects the
        // legacy route. This deliberately reorders the unbound flow below: a
        // malformed or mismatched bound proof still fails closed before the
        // adoption-location error.
        let payload = match parse_body(body) {
            Ok(payload) => payload,
            Err(error) => return parse_error_response(error),
        };
        match require_bound_proof(&payload, stored_binding) {
            Ok(_) => {}
            Err(error) => return bound_proof_error_response(error),
        }
        if payload.get("requestAdoption").is_some() {
            return request_adoption_invalid("requestAdoption");
        }
        return request_adoption_required();
    } else {
        // Unbound precedence is unchanged: liveness is checked before the
        // body is even parsed.
        if session.status != "running" {
            return session_not_live_response(session_id);
        }
        match parse_body(body) {
            Ok(payload) => {
                if payload.get("requestAdoption").is_some() {
                    return request_adoption_invalid("executionBinding");
                }
                payload
            }
            Err(error) => return parse_error_response(error),
        }
    };
    // Validate `data` shape here (client error) instead of letting the
    // runtime surface it as a 500. Required field, must be a string.
    if payload.get("data").and_then(Value::as_str).is_none() {
        return api_error(
            400,
            "invalid_request",
            "input payload requires string field `data`",
            Some(json!({ "sessionId": session_id })),
        );
    }
    // The only legacy input that reaches execution is unbound. Preserve its
    // payload while stripping the reserved O2 proof key as before.
    let mut action_payload = payload.clone();
    if let Value::Object(fields) = &mut action_payload {
        fields.remove("executionBinding");
    }
    match runtime.can_record_session_event(session_id, "input", &action_payload) {
        Some(Ok(true)) | None => {}
        Some(Ok(false)) => {
            return api_error(
                413,
                "input_too_large",
                "Input payload exceeds the daemon event writer capacity.",
                Some(json!({ "sessionId": session_id })),
            );
        }
        Some(Err(error)) => return Err(error.context("failed to preflight input event")),
    }
    let lease_id = Uuid::new_v4().to_string();
    // The lease fences handoff across the action. Only its two individual
    // database writes take turns, never the send or event acknowledgement.
    let turns = writer.map(|writer| writer.turns());
    let acquired = {
        let _turn = turns.map(|gate| gate.for_connection(conn)).transpose()?;
        store::acquire_session_input_lease(conn, &lease_id, session_id, &current_timestamp())?
    };
    if !acquired {
        return api_error(
            409,
            "session_handoff_active",
            "Session input is fenced by a committed handoff takeover.",
            Some(json!({ "sessionId": session_id })),
        );
    }
    let mut action = || {
        runtime
            .send_input(session_id, &action_payload)
            .map_err(SessionEventBoundaryError::Runtime)
    };
    let result = match perform_direct_session_event(
        runtime,
        conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "input",
            payload: action_payload.clone(),
            request_adoption_id: None,
        },
        &mut action,
    ) {
        Ok(()) => json_response(202, &json!({ "ok": true, "accepted": true })),
        Err(SessionEventBoundaryError::Runtime(error)) => {
            // Match the typed sentinel from the daemon runtime instead of
            // substring-matching the error message — refactoring the prose
            // later can't accidentally route the not-live case to the
            // generic 500 path.
            if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                session_not_live_response(session_id)
            } else if error.is::<crate::daemon::EditTurnClosed>() {
                api_error(
                    409,
                    "edit_turn_closed",
                    &error.to_string(),
                    Some(json!({"sessionId":session_id})),
                )
            } else {
                api_error(
                    500,
                    "send_input_failed",
                    &error.to_string(),
                    Some(json!({ "sessionId": session_id })),
                )
            }
        }
        Err(SessionEventBoundaryError::Coordination(error))
        | Err(SessionEventBoundaryError::Persistence(error)) => Err(error),
    };
    let release = {
        let _turn = turns.and_then(|gate| gate.after_action(conn));
        store::release_session_input_lease(conn, &lease_id)
    };
    match (result, release) {
        (Ok(response), Ok(())) => {
            #[cfg(unix)]
            if let Some(writer) = writer.filter(|_| response.status == 202) {
                input.recycle(writer);
            }
            Ok(response)
        }
        (Ok(_), Err(error)) => Err(error.context("failed to release session input lease")),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(release_error)) => Err(error.context(format!(
            "failed to release session input lease: {release_error:#}"
        ))),
    }
}

pub(super) fn kill_session(
    coven_home: &Path,
    session_id: &str,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let conn = store::open_store(&store_path(coven_home))?;
    let Some(session) = store::get_session(&conn, session_id)? else {
        return api_error(
            404,
            "session_not_found",
            "Session was not found.",
            Some(json!({ "sessionId": session_id })),
        );
    };

    let parsed_payload = match parse_body(body) {
        Ok(payload) => Some(payload),
        Err(error) if session.execution_binding.is_some() => {
            return api_error(
                400,
                "invalid_request",
                &error.to_string(),
                Some(json!({ "sessionId": session_id })),
            );
        }
        Err(_) => None,
    };
    if parsed_payload
        .as_ref()
        .and_then(|payload| payload.get("requestAdoption"))
        .is_some()
    {
        return request_adoption_invalid("requestAdoption");
    }

    if let Some(stored_binding) = session.execution_binding.as_ref() {
        // Bound precedence (issue #728 Task 4, §4.3): session lookup, body
        // parse, then complete exact-match proof, run *before* the existing
        // status/external checks below. Unlike input, kill deliberately
        // does NOT reject an elapsed `expiresAt` — an exact-matching but
        // expired proof is still accepted, so a caller can always tear down
        // a session it can prove it owns.
        let payload = parsed_payload.expect("bound kill body was parsed above");
        if let Err(error) = require_bound_proof(&payload, stored_binding) {
            return bound_proof_error_response(error);
        }
    }
    // Unbound kill bodies are parsed only to reject the reserved O3 member;
    // every other body shape remains unvalidated and ignored.

    if session.status != "running" {
        return session_not_live_response(session_id);
    }
    if session.external {
        return api_error(
            422,
            "external_session_not_killable",
            "External sessions are not managed by the daemon; use POST /sessions/<id>/complete to mark them finished.",
            Some(json!({ "sessionId": session_id })),
        );
    }

    let kill_payload = json!({ "status": "killed" });
    let mut action = || {
        runtime
            .kill_session(session_id)
            .map_err(SessionEventBoundaryError::Runtime)?;
        // Signal immediately. Drop the turn before waiting for the kill
        // event, since the event writer needs its own turn to commit.
        let _turn = runtime
            .registration_writer()
            .and_then(|writer| writer.turns().after_action(&conn));
        let now = current_timestamp();
        store::update_session_status(&conn, session_id, "killed", None, &now)
            .map_err(SessionEventBoundaryError::Coordination)
    };
    match perform_direct_session_event(
        runtime,
        &conn,
        coven_home,
        DirectSessionEvent {
            session_id,
            kind: "kill",
            payload: kill_payload,
            request_adoption_id: None,
        },
        &mut action,
    ) {
        Ok(()) => {
            crate::coven_calls::settle_session_or_warn(coven_home, &conn, session_id, None);
            json_response(202, &json!({ "ok": true, "accepted": true }))
        }
        // Same structured-error pattern as the launch + input handlers: a
        // runtime kill failure (libc::kill returning EPERM, etc.) must
        // become a 500 response, not an Err that brings down the daemon.
        Err(SessionEventBoundaryError::Runtime(error)) => {
            if error
                .downcast_ref::<crate::daemon::NotLiveError>()
                .is_some()
            {
                session_not_live_response(session_id)
            } else {
                // `{:#}` keeps the cause chain: `Display` alone prints only the
                // outermost context and drops which native wait actually failed.
                api_error(
                    500,
                    "kill_failed",
                    &format!("{error:#}"),
                    Some(json!({ "sessionId": session_id })),
                )
            }
        }
        Err(SessionEventBoundaryError::Coordination(error))
        | Err(SessionEventBoundaryError::Persistence(error)) => Err(error),
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CastResultDto {
    pub(super) accepted: bool,
    pub(super) cast_id: String,
    pub(super) echo: String,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct OverviewDto {
    pub(super) active_familiars: u32,
    pub(super) total_familiars: u32,
    pub(super) open_sessions: u32,
    pub(super) skills_count: u32,
    pub(super) average_skill_score: u32,
    pub(super) research_iterations: u32,
    pub(super) last_research_delta: i32,
}

pub(super) fn report_coven_calls(
    coven_home: &Path,
    filter: crate::coven_calls::CallFilter<'_>,
) -> Result<Vec<crate::coven_calls::CovenCallRecord>> {
    // Read-only, and a missing store stays missing.
    match store::open_existing_store_read_only(&store_path(coven_home)) {
        Ok(conn) => crate::coven_calls::report_calls(coven_home, conn.as_ref(), filter),
        // Closed calls stay readable from their copy. A linked running call
        // needs its session, so it needs the store.
        Err(error) => crate::coven_calls::closed_calls_in_copy(coven_home, filter)?.ok_or(error),
    }
}

pub(super) fn list_sessions_response(
    coven_home: &Path,
    query: Option<&str>,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let query = query.unwrap_or_default();
    let limit = query_param(query, "limit");
    let cursor = query_param(query, "cursor");
    let include_archived = query_param(query, "includeArchived");
    if limit.is_none() && cursor.is_none() && include_archived.is_none() {
        reap_stale_created_sessions_if_due(coven_home, pool);
        let sessions = with_read_store(pool, coven_home, |conn| store::list_sessions(conn))?;
        return json_response(200, &sessions);
    }

    let limit = match limit {
        Some(raw) => match raw.parse::<usize>() {
            Ok(limit) if (1..=store::MAX_SESSION_PAGE_LIMIT).contains(&limit) => limit,
            _ => {
                return api_error(
                    400,
                    "invalid_request",
                    "Query parameter `limit` must be an integer between 1 and 1000.",
                    Some(json!({ "limit": raw })),
                )
            }
        },
        None => store::DEFAULT_SESSION_PAGE_LIMIT,
    };
    let include_archived = match include_archived {
        Some("true") => true,
        Some("false") | None => false,
        Some(raw) => {
            return api_error(
                400,
                "invalid_request",
                "Query parameter `includeArchived` must be `true` or `false`.",
                Some(json!({ "includeArchived": raw })),
            )
        }
    };
    if let Some(cursor) = cursor {
        if let Err(error) = store::validate_session_cursor(cursor) {
            return api_error(
                400,
                "invalid_request",
                "Query parameter `cursor` is invalid.",
                Some(json!({ "cursor": cursor, "detail": error.to_string() })),
            );
        }
    }
    reap_stale_created_sessions_if_due(coven_home, pool);
    let page = with_read_store(pool, coven_home, |conn| {
        store::list_session_page(
            conn,
            store::SessionListQuery {
                limit,
                cursor,
                include_archived,
            },
        )
    })?;
    json_response(
        200,
        &SessionPageResponse {
            sessions: page.sessions,
            next_cursor: page.next_cursor,
        },
    )
}

#[cfg(test)]
pub(super) fn overview_response(coven_home: &Path) -> Result<ApiResponse> {
    overview_response_with_pool(coven_home, None)
}

pub(super) fn overview_response_with_pool(
    coven_home: &Path,
    pool: Option<&store::pool::StorePool>,
) -> Result<ApiResponse> {
    let (open_sessions, open_familiars) =
        with_read_store(pool, coven_home, |conn| store::open_session_summary(conn))?;

    // Dashboard semantics: a partial overview beats a 500, so unreadable
    // side sources degrade to empty. The leaf routes (/familiars, /skills,
    // /research) still report their own read errors loudly.
    let familiars = crate::cockpit_sources::read_familiars(coven_home).unwrap_or_default();
    let skills = crate::cockpit_sources::scan_skills(coven_home).unwrap_or_default();
    let research = crate::cockpit_sources::read_research(coven_home).unwrap_or_default();

    let roster: HashSet<&str> = familiars.iter().map(|f| f.id.as_str()).collect();
    let active_familiars = open_familiars
        .iter()
        .filter(|id| roster.contains(id.as_str()))
        .count() as u32;

    let average_skill_score = if skills.is_empty() {
        0
    } else {
        let sum: f64 = skills.iter().map(|s| s.score).sum();
        (sum / skills.len() as f64).round() as u32
    };

    json_response(
        200,
        &OverviewDto {
            active_familiars,
            total_familiars: familiars.len() as u32,
            open_sessions,
            skills_count: skills.len() as u32,
            average_skill_score,
            research_iterations: research.len() as u32,
            last_research_delta: research
                .last()
                .map(|row| row.delta.round() as i32)
                .unwrap_or(0),
        },
    )
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CastCodeDto {
    pub(super) code: &'static str,
    pub(super) description: &'static str,
    #[serde(rename = "type")]
    pub(super) code_type: &'static str,
}

pub(super) fn cast_codes_response() -> Result<ApiResponse> {
    let codes = [
        CastCodeDto {
            code: "~?",
            description: "Status all familiars",
            code_type: "status",
        },
        CastCodeDto {
            code: "~?{familiar}",
            description: "Status of specific familiar",
            code_type: "status",
        },
        CastCodeDto {
            code: "~>{familiar}",
            description: "Switch to familiar",
            code_type: "switch",
        },
        CastCodeDto {
            code: "~delegate:{familiar}",
            description: "Delegate task to familiar",
            code_type: "delegate",
        },
        CastCodeDto {
            code: "~broadcast *",
            description: "Broadcast to all familiars",
            code_type: "broadcast",
        },
        CastCodeDto {
            code: "~^ resume",
            description: "Resume interrupted context",
            code_type: "resume",
        },
        CastCodeDto {
            code: "~<handoff",
            description: "Hand off context to target",
            code_type: "handoff",
        },
    ];
    json_response(200, &codes)
}

pub(super) fn submit_cast(
    coven_home: &Path,
    body: Option<&str>,
    runtime: &dyn SessionRuntime,
) -> Result<ApiResponse> {
    let payload = match parse_body(body) {
        Ok(payload) => payload,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let code = match required_string(&payload, "code") {
        Ok(code) => code,
        Err(error) => {
            return api_error(400, "invalid_request", &error.to_string(), None);
        }
    };
    let target = payload
        .get("target")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    let cast_id = format!("cast-{}", Uuid::new_v4().simple());
    let echo = match &target {
        Some(t) => format!("{code} → {t}"),
        None => code.clone(),
    };

    let session_id = target.as_deref().unwrap_or("__cockpit__");
    let cast_event = json!({ "cast_id": cast_id, "code": code, "target": target });
    if let Some(response) = with_write_store(runtime.store_pool(), coven_home, |conn| {
        if session_id == "__cockpit__" {
            ensure_cockpit_session(conn)?;
        } else if store::get_session(conn, session_id)?.is_none() {
            return Ok(Some(api_error(
                404,
                "session_not_found",
                "Target session was not found.",
                Some(json!({ "sessionId": session_id })),
            )?));
        }
        if target.is_some() {
            match runtime.can_record_session_event(session_id, "cast", &cast_event) {
                Some(Ok(true)) | None => {}
                Some(Ok(false)) => {
                    return Ok(Some(api_error(
                        413,
                        "cast_too_large",
                        "Cast payload exceeds the daemon event writer capacity.",
                        Some(json!({ "sessionId": session_id })),
                    )?));
                }
                Some(Err(error)) => return Err(error.context("failed to preflight cast event")),
            }
            record_direct_session_event(runtime, conn, coven_home, session_id, "cast", cast_event)?;
        } else {
            insert_event(conn, coven_home, session_id, "cast", cast_event)?;
        }
        Ok(None)
    })? {
        return Ok(response);
    }
    json_response(
        202,
        &CastResultDto {
            accepted: true,
            cast_id,
            echo,
        },
    )
}

pub(super) fn ensure_cockpit_session(conn: &rusqlite::Connection) -> Result<()> {
    // INSERT OR IGNORE keeps this atomic under concurrent Unix + TCP accept
    // loops — both transports can race the first cast through this path.
    let now = current_timestamp();
    let record = store::SessionRecord {
        id: "__cockpit__".into(),
        project_root: "(cockpit)".into(),
        harness: "cockpit".into(),
        title: "Cockpit Cast Codes".into(),
        status: "idle".into(),
        exit_code: None,
        archived_at: None,
        created_at: now.clone(),
        updated_at: now,
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    };
    store::insert_session_if_absent(conn, &record)?;
    Ok(())
}

pub(super) fn session_not_live_response(session_id: &str) -> Result<ApiResponse> {
    api_error(
        409,
        "session_not_live",
        "Session is not live.",
        Some(json!({ "sessionId": session_id })),
    )
}
