// #1716: genuine openings come only from the supported output-auto request.
// Corrupt artifact/history injections happen with the owned daemon stopped;
// none seeds an approval or turns diagnostic classification into authority.

fn run_lifecycle_journey(
    name: &str,
    journey: impl FnOnce(&mut ThreadsFixture, &str) -> Result<()>,
) -> Result<()> {
    let capability = Uuid::new_v4().to_string();
    run_fixture_journey(
        name,
        |evidence| {
            ThreadsFixture::start_with_setup_and_start(
                evidence,
                |home, workspace| {
                    seed_clock(home, &capability)?;
                    seed_output_auto(home, workspace, true)
                },
                |fixture| {
                    fixture.start_owned_daemon_with_readiness(|child, home| {
                        child.wait_for_health(home)
                    })
                },
            )
        },
        |fixture| journey(fixture, &capability),
    )
}

fn write_evidence(fixture: &ThreadsFixture, name: &str, value: &Value) -> Result<()> {
    fs::create_dir_all(&fixture.artifact_dir)?;
    let value = sanitize_json_strings(value, &|text| fixture.sanitize_fixture_text(text));
    fs::write(
        fixture
            .artifact_dir
            .join(format!("audit-lifecycle-{name}.json")),
        serde_json::to_vec_pretty(&value)?,
    )?;
    Ok(())
}

fn all_audit_columns(fixture: &ThreadsFixture) -> Result<Vec<Value>> {
    let connection = fixture.store()?;
    let mut statement = connection.prepare("SELECT * FROM ward_audit ORDER BY id")?;
    let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
    let rows = statement.query_map([], |row| {
        let mut values = serde_json::Map::new();
        for (index, name) in names.iter().enumerate() {
            use rusqlite::types::ValueRef;
            let value = match row.get_ref(index)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(value) => json!({"integer": value}),
                ValueRef::Real(value) => json!({"real_bits": value.to_bits()}),
                ValueRef::Text(bytes) => json!({"text_hex": hex_bytes(bytes)}),
                ValueRef::Blob(bytes) => json!({"blob_hex": hex_bytes(bytes)}),
            };
            values.insert(name.clone(), value);
        }
        Ok(Value::Object(values))
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(Into::into)
}

fn metadata_inventory(root: &Path) -> Result<Vec<Value>> {
    fn visit(root: &Path, path: &Path, entries: &mut Vec<Value>) -> Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        let modified = metadata.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::MetadataExt;
            Some(metadata.mode())
        };
        #[cfg(not(unix))]
        let mode: Option<u32> = None;
        entries.push(json!({
            "path": path.strip_prefix(root)?.to_string_lossy(),
            "size": metadata.len(),
            "directory": metadata.is_dir(),
            "symlink": metadata.file_type().is_symlink(),
            "readonly": metadata.permissions().readonly(),
            "mode": mode,
            "modified": [modified.as_secs(), u64::from(modified.subsec_nanos())],
        }));
        if metadata.is_dir() {
            let mut children = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children {
                visit(root, &child.path(), entries)?;
            }
        }
        Ok(())
    }
    let mut entries = Vec::new();
    if root.exists() {
        visit(root, root, &mut entries)?;
    }
    Ok(entries)
}

fn state(fixture: &ThreadsFixture) -> Result<Value> {
    let database = fixture.coven_home.join("coven.sqlite3");
    let conn = fixture.store()?;
    let mut stmt = conn.prepare("SELECT proposal_id, submission_id, envelope, visibility_interrupted FROM coven_window_replay ORDER BY proposal_id")?;
    let copies = stmt
        .query_map([], |row| {
            let body: Vec<u8> = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                hex_bytes(&Sha256::digest(body)),
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(json!({
        "audit_rows": ward_audit_jsonl(&database)?,
        "audit_all_columns": all_audit_columns(fixture)?,
        "window_replay_copies": copies,
        "schema": sqlite_schema(&database)?,
        "pending": inventory(&fixture.coven_home.join("pending"))?,
        "workspace": inventory(&fixture.workspace)?,
        "target_bytes": fs::read(fixture.workspace.join(FORMAT_PATH))?,
    }))
}

fn census(fixture: &ThreadsFixture, id: &str, label: &str, expected: &str) -> Result<Value> {
    census_with_count(fixture, id, label, expected, 1)
}

fn census_with_count(
    fixture: &ThreadsFixture,
    id: &str,
    label: &str,
    expected: &str,
    count: usize,
) -> Result<Value> {
    let observe = || -> Result<Value> {
        Ok(json!({
            "logical_state": state(fixture)?,
            "pending_metadata": metadata_inventory(&fixture.coven_home.join("pending"))?,
            "workspace_metadata": metadata_inventory(&fixture.workspace)?,
        }))
    };
    let before = observe()?;
    let output = fixture.daemon_command(&["ward", "audit-census", "--json"])?;
    let after = observe()?;
    write_evidence(
        fixture,
        label,
        &json!({
            "command": ["coven", "ward", "audit-census", "--json"],
            "exit_code": output.status.code(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
            "before": before,
            "after": after,
            "daemon_pid": fixture.current_daemon_pid(),
            "daemon_stopped": fixture.stopped,
        }),
    )?;
    anyhow::ensure!(
        before == after,
        "census changed authoritative state at {label}"
    );
    anyhow::ensure!(output.status.success(), "census failed: {output:?}");
    let report: Value = serde_json::from_slice(&output.stdout)?;
    let windows = report["windows"].as_array().context("census windows")?;
    let window = windows
        .iter()
        .find(|window| window["proposalId"] == id)
        .context("census omitted the real opening")?;
    anyhow::ensure!(report["complete"] == true && windows.len() == count);
    anyhow::ensure!(
        window["classification"] == expected,
        "unexpected classification at {label}: {report}"
    );
    Ok(window.clone())
}

fn stage(fixture: &mut ThreadsFixture) -> Result<(String, PathBuf)> {
    let staged = submit_output_auto(fixture)?;
    let id = staged["proposalId"]
        .as_str()
        .context("proposal id")?
        .to_owned();
    let pending = PathBuf::from(staged["pendingPath"].as_str().context("pending path")?);
    write_evidence(
        fixture,
        "intake",
        &json!({
            "provenance": "supported_owner_ipc_daemon_intake",
            "request": fixture.last_request,
            "response": fixture.last_response,
            "pending_document": serde_json::from_slice::<Value>(&fs::read(&pending)?)?,
        }),
    )?;
    Ok((id, pending))
}

fn open(fixture: &mut ThreadsFixture, capability: &str) -> Result<(String, PathBuf)> {
    let (id, pending) = stage(fixture)?;
    tick_scheduler(fixture, capability)?;
    let (submitted, opened, terminals): (i64, i64, i64) = fixture.store()?.query_row(
        "SELECT SUM(event_type='proposal_submitted'), SUM(event_type='proposal_window_opened'),
                SUM(event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed',?2))
         FROM ward_audit WHERE proposal_id=?1",
        [id.as_str(), coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    anyhow::ensure!(
        (submitted, opened, terminals) == (1, 1, 0),
        "intake/scheduler did not create one undecided window"
    );
    Ok((id, pending))
}

#[test]
fn audit_lifecycle_live_window_and_deadline_restart_settlement() -> Result<()> {
    run_lifecycle_journey("audit-lifecycle-live-settlement", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        let document: Value = serde_json::from_slice(&fs::read(&pending)?)?;
        // The API response wraps scheduledProposal; the stored document is
        // that proposal itself, with the extra persisted evidence fields.
        let scheduled = &document;
        let earliest: time::OffsetDateTime =
            serde_json::from_value(scheduled["earliest_close"].clone())?;
        let deadline: time::OffsetDateTime =
            serde_json::from_value(scheduled["veto_deadline"].clone())?;
        anyhow::ensure!(earliest == fixture_time(60)? && deadline == fixture_time(3600)?);
        anyhow::ensure!(fixture.current_daemon_pid().is_some());
        census(fixture, &id, "live", "open_unverified")?;
        advance_clock_to_offset(fixture, capability, 59)?;
        tick_scheduler(fixture, capability)?;
        census(fixture, &id, "before-minimum-visible", "open_unverified")?;
        fixture.restart_daemon()?;
        advance_clock_to_offset(fixture, capability, 3599)?;
        tick_scheduler(fixture, capability)?;
        census(fixture, &id, "restart-before-deadline", "open_unverified")?;
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        advance_clock_to_offset(fixture, capability, 3600)?;
        tick_scheduler(fixture, capability)?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_approved", "applied", json!(true))?;
        let applies: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
            [&id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(
            applies == 1,
            "settlement did not record exactly one applied write"
        );
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_AFTER);
        let settled = state(fixture)?;
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_approved", "applied", json!(true))?;
        anyhow::ensure!(
            state(fixture)? == settled,
            "restart changed settled authority/effects"
        );
        census(
            fixture,
            &id,
            "settled-after-second-restart",
            "typed_terminal_recorded",
        )?;
        Ok(())
    })
}

#[derive(Clone, Copy)]
enum Corruption {
    Pending,
    Claim,
    ExpiredClaimName,
    Orphan,
    ApplyIntent,
}

fn corrupt_case(name: &str, corruption: Corruption) -> Result<()> {
    run_lifecycle_journey(name, |fixture, capability| {
        let (id, pending) = if matches!(corruption, Corruption::Orphan) {
            let (id, pending) = stage(fixture)?;
            fixture.stop_daemon()?;
            // Model an upgrade from a store whose producer had no marker.
            // The new daemon must install its boundary before opening the window.
            let removed = fixture.store()?.execute(
                "DELETE FROM store_meta WHERE key='threads_window_durability_v1'",
                [],
            )?;
            anyhow::ensure!(removed == 1);
            fixture.start_daemon()?;
            tick_scheduler(fixture, capability)?;
            let (submitted, boundary, opened): (i64, String, i64) = fixture.store()?.query_row(
                "SELECT s.id, m.value, o.id FROM ward_audit s JOIN ward_audit o
                 ON o.proposal_id=s.proposal_id CROSS JOIN store_meta m
                 WHERE s.proposal_id=?1 AND s.event_type='proposal_submitted'
                 AND o.event_type='proposal_window_opened' AND m.key='threads_window_durability_v1'",
                [&id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let boundary: i64 = boundary.parse()?;
            anyhow::ensure!(submitted <= boundary && boundary < opened);
            (id, pending)
        } else {
            open(fixture, capability)?
        };
        if matches!(corruption, Corruption::ExpiredClaimName) {
            advance_clock_to_offset(fixture, capability, 3601)?;
        }
        fixture.stop_daemon()?;
        anyhow::ensure!(fixture.current_daemon_pid().is_none());
        let original = state(fixture)?;
        let claim = pending.with_extension("json.approve.deciding");
        match corruption {
            Corruption::Pending => fs::write(&pending, "not a valid proposal")?,
            Corruption::Claim => {
                fs::rename(&pending, &claim)?;
                fs::write(&claim, "not a valid proposal")?;
            }
            Corruption::ExpiredClaimName => fs::rename(&pending, &claim)?,
            Corruption::Orphan => {
                // A pre-recovery producer left only audit metadata. Model the
                // absence of a retained envelope before checking legacy holds.
                fixture.store()?.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1", [&id])?;
                fs::remove_file(&pending)?;
            }
            Corruption::ApplyIntent => {
                fs::rename(&pending, &claim)?;
                // Explicit corrupt-history injection, not a daemon-created
                // apply intent or evidence that any write actually occurred.
                fixture.store()?.execute(
                        "INSERT INTO ward_audit (event_type, proposal_id, familiar_id, ward_hash,
                         decision, files_touched, submitted_at, decided_at)
                         SELECT 'validation_verdict', proposal_id, familiar_id, ward_hash,
                         'proposal-apply-intent', files_touched, submitted_at, decided_at
                         FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
                        [&id],
                    )?;
            }
        }
        write_evidence(
            fixture,
            "corruption",
            &json!({
                "opening_provenance": "supported_owner_ipc_daemon_intake",
                "mutation_provenance": "synthetic_corruption_while_owned_daemon_stopped",
                "daemon_pid": fixture.current_daemon_pid(),
                "clock": serde_json::from_slice::<Value>(&fs::read(fixture.coven_home.join(
                    "test-fixtures/threads-deterministic-clock/state.json"))?)?,
                "before_corruption": original,
                "after_corruption": state(fixture)?,
            }),
        )?;
        let (before, after) = match corruption {
            Corruption::Orphan => ("orphaned_opening", "orphaned_opening"),
            Corruption::ApplyIntent => ("unprovable_apply", "unprovable_apply"),
            _ => ("open_unverified", "quarantined_opening"),
        };
        let unverified = census(fixture, &id, "before-restart", before)?;
        anyhow::ensure!(unverified["terminalRows"] == json!([]));
        fixture.start_daemon()?;
        if matches!(corruption, Corruption::Orphan) {
            advance_clock_to_offset(fixture, capability, 7200)?;
        }
        tick_scheduler(fixture, capability)?;
        let recovered = census(fixture, &id, "after-restart", after)?;
        anyhow::ensure!(
            recovered["terminalRows"] == json!([]),
            "recovery invented a terminal"
        );
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        let applied: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
            [&id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(applied == 0, "corrupt state gained applied-write evidence");
        let recovered_state = state(fixture)?;
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        census(fixture, &id, "second-restart", after)?;
        if !matches!(corruption, Corruption::Orphan) {
            let detail =
                fixture.request("GET", &format!("/api/v1/threads/proposals/{id}"), None)?;
            anyhow::ensure!(detail.status == 404, "{detail:?}");
        }
        anyhow::ensure!(
            state(fixture)? == recovered_state,
            "second restart changed unresolved authority/effects"
        );
        Ok(())
    })
}

#[test]
fn audit_lifecycle_malformed_pending_is_not_live_authority() -> Result<()> {
    corrupt_case("audit-lifecycle-malformed-pending", Corruption::Pending)
}

#[test]
fn audit_lifecycle_malformed_claim_is_not_live_authority() -> Result<()> {
    corrupt_case("audit-lifecycle-malformed-claim", Corruption::Claim)
}

#[test]
fn audit_lifecycle_expired_unverified_claim_name_is_not_liveness() -> Result<()> {
    corrupt_case(
        "audit-lifecycle-expired-claim-name",
        Corruption::ExpiredClaimName,
    )
}

#[test]
fn audit_lifecycle_orphaned_real_opening_is_reported_without_repair() -> Result<()> {
    corrupt_case("audit-lifecycle-orphaned-opening", Corruption::Orphan)
}

#[test]
fn audit_lifecycle_injected_unprovable_intent_is_not_an_apply() -> Result<()> {
    corrupt_case("audit-lifecycle-unprovable-intent", Corruption::ApplyIntent)
}

#[test]
fn audit_lifecycle_real_crash_left_claim_replays_or_stays_unresolved() -> Result<()> {
    for (case, missing_ward, partial) in [
        ("audit-lifecycle-real-claim-missing-ward-false", false, false),
        ("audit-lifecycle-real-claim-missing-ward-true", true, false),
        ("audit-lifecycle-lost-claim-partial-target", false, true),
    ] {
        run_lifecycle_journey(
            case,
            |fixture, capability| {
                let (id, pending) = open(fixture, capability)?;
                arm_final_commit_pause(fixture, capability)?;
                advance_clock_to_offset(fixture, capability, 3600)?;
                let home = fixture.coven_home.clone();
                let body = json!({"capability": capability});
                let tick = thread::spawn(move || {
                    daemon_http_request(
                        &home,
                        "POST",
                        "/api/v1/internal/threads/test-clock/tick",
                        Some(&body),
                    )
                });
                if let Err(error) = wait_for_final_commit_pause(fixture) {
                    release_final_commit_pause(fixture, capability)?;
                    let _ = tick.join();
                    return Err(error);
                }
                fixture.crash_daemon()?;
                let interrupted = tick
                    .join()
                    .map_err(|_| anyhow::anyhow!("controlled tick panicked"))?;
                anyhow::ensure!(
                    interrupted.is_err(),
                    "crash returned completed apply evidence"
                );
                anyhow::ensure!(fixture.current_daemon_pid().is_none());
                let claim = pending.with_extension("json.approve.deciding");
                let document: Value = serde_json::from_slice(&fs::read(&claim)?)?;
                anyhow::ensure!(
                    document["decisionState"].is_object(),
                    "daemon did not persist an applying claim"
                );
                anyhow::ensure!(!pending.exists());
                anyhow::ensure!(
                    fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
                );
                write_evidence(
                    fixture,
                    "real-claim",
                    &json!({
                        "opening_provenance": "supported_owner_ipc_daemon_intake",
                        "claim_and_intent_provenance": "daemon_scheduler_at_deadline_before_final_commit",
                        "interruption": "owned_process_termination_at_existing_test_pause_not_physical_power_loss",
                        "interrupted_rpc_error": interrupted.err().map(|error| format!("{error:#}")),
                        "claim_document": document,
                        "daemon_pid": fixture.current_daemon_pid(),
                        "state": state(fixture)?,
                    }),
                )?;
                census(fixture, &id, "crash-left-claim", "unprovable_apply")?;
                let clock = fixture
                    .coven_home
                    .join("test-fixtures/threads-deterministic-clock");
                fs::remove_file(clock.join("pause-final-commit"))?;
                fs::remove_file(clock.join("pause-final-commit.reached"))?;
                if partial {
                    // Keep the genuine durable intent, lose the envelope, and
                    // leave target bytes matching neither before nor after.
                    fs::remove_file(&claim)?;
                    fs::write(fixture.workspace.join(FORMAT_PATH), b"partial")?;
                }
                if missing_ward {
                    fs::remove_file(fixture.workspace.join("ward.toml"))?;
                }
                fixture.start_daemon()?;
                tick_scheduler(fixture, capability)?;
                tick_scheduler(fixture, capability)?;
                anyhow::ensure!(
                    !claim.exists(),
                    "restart left the stale active claim in place"
                );
                let expected = if partial {
                    anyhow::ensure!(fs::read(fixture.workspace.join(FORMAT_PATH))? == b"partial");
                    let observed = census(fixture, &id, "partial-target", "unprovable_apply")?;
                    anyhow::ensure!(observed["terminalRows"] == json!([]));
                    anyhow::ensure!(observed["applyIntentRows"].as_array().is_some_and(|r| r.len() == 1));
                    "unprovable_apply"
                } else if missing_ward {
                    anyhow::ensure!(
                        fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
                    );
                    let unresolved = census(fixture, &id, "replayed-claim", "unprovable_apply")?;
                    anyhow::ensure!(unresolved["terminalRows"] == json!([]));
                    anyhow::ensure!(
                        unresolved["artifacts"]["quarantine"].as_u64().unwrap_or(0) > 0
                    );
                    "unprovable_apply"
                } else {
                    anyhow::ensure!(
                        fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_AFTER
                    );
                    assert_window_terminal(
                        fixture,
                        &id,
                        "proposal_approved",
                        "applied",
                        json!(true),
                    )?;
                    census(fixture, &id, "replayed-claim", "typed_terminal_recorded")?;
                    let applies: i64 = fixture.store()?.query_row(
                        "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
                        [&id], |row| row.get(0))?;
                    anyhow::ensure!(applies == 1);
                    "typed_terminal_recorded"
                };
                let recovered = state(fixture)?;
                fixture.restart_daemon()?;
                tick_scheduler(fixture, capability)?;
                census(fixture, &id, "real-claim-second-restart", expected)?;
                let detail =
                    fixture.request("GET", &format!("/api/v1/threads/proposals/{id}"), None)?;
                anyhow::ensure!(detail.status == 404, "{detail:?}");
                anyhow::ensure!(
                    state(fixture)? == recovered,
                    "second replay changed authority/effects"
                );
                Ok(())
            },
        )?;
    }
    Ok(())
}

// #1949 (coven-threads#144 option B): the owner's outcome-unknown close.
// Only the owner-gated IPC route writes it. Every window here comes from the
// supported intake and the real scheduler; the interruption is the existing
// final-commit pause plus an owned-process crash, not physical power loss.

const OWNER_RATIONALE: &str =
    "Synthetic fixture: the daemon stopped mid-apply and the owner cannot tell whether it wrote.";

fn owner_close_outcome_unknown(
    fixture: &mut ThreadsFixture,
    id: &str,
    body: &Value,
) -> Result<HttpResponse> {
    fixture.request(
        "POST",
        &format!("/api/v1/threads/proposals/{id}/close-outcome-unknown"),
        Some(body),
    )
}

fn outcome_unknown_rows(fixture: &ThreadsFixture, id: &str) -> Result<Vec<Value>> {
    let event = coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag();
    Ok(all_audit_columns(fixture)?
        .into_iter()
        .filter(|row| {
            row["proposal_id"]["text_hex"] == json!(hex_bytes(id.as_bytes()))
                && row["event_type"]["text_hex"] == json!(hex_bytes(event.as_bytes()))
        })
        .collect())
}

fn intent_rows(fixture: &ThreadsFixture, id: &str) -> Result<Vec<Value>> {
    Ok(all_audit_columns(fixture)?
        .into_iter()
        .filter(|row| {
            row["proposal_id"]["text_hex"] == json!(hex_bytes(id.as_bytes()))
                && row["decision"]["text_hex"] == json!(hex_bytes(b"proposal-apply-intent"))
        })
        .collect())
}

/// Every file kept for one proposal under `pending/`, quarantine included,
/// by name, size and digest. The owner close attests about this evidence and
/// must leave it where it is (#1951 review M4).
fn retained_artifacts(fixture: &ThreadsFixture, id: &str) -> Result<Vec<String>> {
    Ok(inventory(&fixture.coven_home.join("pending"))?
        .lines()
        .filter(|line| line.contains(id))
        .map(str::to_owned)
        .collect())
}

/// Keep an inspectable copy of the ephemeral store next to the evidence.
fn retain_store(fixture: &ThreadsFixture, label: &str) -> Result<PathBuf> {
    fs::create_dir_all(&fixture.artifact_dir)?;
    let copy = fixture
        .artifact_dir
        .join(format!("audit-lifecycle-{label}.sqlite3"));
    anyhow::ensure!(!copy.exists(), "store copy {label} already retained");
    fixture
        .store()?
        .execute("VACUUM INTO ?1", [copy.to_string_lossy()])?;
    Ok(copy)
}

/// Drive the real scheduler into an interrupted apply and restart until the
/// window is held: one apply intent row, no terminal, no live claim.
fn held_interrupted_apply(
    fixture: &mut ThreadsFixture,
    capability: &str,
    partial: bool,
) -> Result<String> {
    let (id, pending) = open(fixture, capability)?;
    // Not held while the window is live.
    let live = owner_close_outcome_unknown(fixture, &id, &json!({"rationale": OWNER_RATIONALE}))?;
    anyhow::ensure!(
        live.status == 409 && live.body["why"] == "proposal-veto-window-open",
        "owner close during the live window: {live:?}"
    );
    arm_final_commit_pause(fixture, capability)?;
    advance_clock_to_offset(fixture, capability, 3600)?;
    let home = fixture.coven_home.clone();
    let body = json!({"capability": capability});
    let tick = thread::spawn(move || {
        daemon_http_request(&home, "POST", "/api/v1/internal/threads/test-clock/tick", Some(&body))
    });
    if let Err(error) = wait_for_final_commit_pause(fixture) {
        release_final_commit_pause(fixture, capability)?;
        let _ = tick.join();
        return Err(error);
    }
    fixture.crash_daemon()?;
    let interrupted = tick
        .join()
        .map_err(|_| anyhow::anyhow!("controlled tick panicked"))?;
    anyhow::ensure!(interrupted.is_err(), "crash returned completed apply evidence");
    let claim = pending.with_extension("json.approve.deciding");
    let clock = fixture
        .coven_home
        .join("test-fixtures/threads-deterministic-clock");
    fs::remove_file(clock.join("pause-final-commit"))?;
    fs::remove_file(clock.join("pause-final-commit.reached"))?;
    if partial {
        // Keep the genuine durable intent, lose the envelope, and leave
        // target bytes matching neither before nor after.
        fs::remove_file(&claim)?;
        fs::write(fixture.workspace.join(FORMAT_PATH), b"partial")?;
    } else {
        fs::remove_file(fixture.workspace.join("ward.toml"))?;
    }
    fixture.start_daemon()?;
    tick_scheduler(fixture, capability)?;
    tick_scheduler(fixture, capability)?;
    anyhow::ensure!(!claim.exists(), "restart left the stale active claim in place");
    let held = census(fixture, &id, "owner-close-held", "unprovable_apply")?;
    anyhow::ensure!(held["terminalRows"] == json!([]));
    anyhow::ensure!(held["applyIntentRows"].as_array().is_some_and(|rows| rows.len() == 1));
    // The reconciler and scheduler never write the close on their own.
    fixture.restart_daemon()?;
    tick_scheduler(fixture, capability)?;
    anyhow::ensure!(
        outcome_unknown_rows(fixture, &id)?.is_empty(),
        "an outcome-unknown close appeared without the owner command"
    );
    census(fixture, &id, "owner-close-held-after-restart", "unprovable_apply")?;
    Ok(id)
}

#[test]
fn audit_lifecycle_owner_closes_held_interrupted_apply_exactly_once() -> Result<()> {
    for (case, partial) in [
        ("audit-lifecycle-owner-close-missing-ward", false),
        ("audit-lifecycle-owner-close-partial-target", true),
    ] {
        run_lifecycle_journey(case, |fixture, capability| {
            let id = held_interrupted_apply(fixture, capability, partial)?;
            let target_before = fs::read(fixture.workspace.join(FORMAT_PATH))?;
            let intents_before = intent_rows(fixture, &id)?;
            anyhow::ensure!(intents_before.len() == 1);
            let held_store = retain_store(fixture, "owner-close-held")?;

            // The owner comes from the transport: owner fields in the request
            // (a daemon naming itself) and blank rationales are refused.
            let forged = owner_close_outcome_unknown(
                fixture,
                &id,
                &json!({"rationale": OWNER_RATIONALE, "ownerPrincipal": "coven:scheduler"}),
            )?;
            anyhow::ensure!(forged.status == 400, "forged owner field: {forged:?}");
            let blank = owner_close_outcome_unknown(fixture, &id, &json!({"rationale": " \t"}))?;
            anyhow::ensure!(blank.status == 400, "blank rationale: {blank:?}");
            #[cfg(unix)]
            {
                use std::io::{BufRead, BufReader, Write};
                use std::net::{TcpListener, TcpStream};
                fixture.stop_daemon()?;
                let port = TcpListener::bind("127.0.0.1:0")?;
                let address = port.local_addr()?;
                drop(port);
                fixture.start_owned_daemon_with_transport(Some(address), |daemon, home| {
                    daemon.wait_for_health(home)
                })?;
                let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))?;
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                let body = json!({"rationale": OWNER_RATIONALE}).to_string();
                write!(
                    stream,
                    "POST /api/v1/threads/proposals/{id}/close-outcome-unknown HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                let mut status = String::new();
                BufReader::new(stream).read_line(&mut status)?;
                let code = status.split_whitespace().nth(1).map(str::to_owned);
                anyhow::ensure!(
                    matches!(code.as_deref(), Some("401" | "403")),
                    "unexpected non-owner response: {status}"
                );
                write_evidence(fixture, "owner-close-non-owner", &json!({"transport": "tcp", "http_status": code}))?;
            }
            anyhow::ensure!(outcome_unknown_rows(fixture, &id)?.is_empty(), "a refused request wrote");
            let artifacts_before = retained_artifacts(fixture, &id)?;
            if !partial {
                // The interrupted claim was quarantined at restart, so the
                // comparisons below have something to lose. The inventory
                // prints native separators, so compare path components.
                anyhow::ensure!(
                    artifacts_before
                        .iter()
                        .any(|line| Path::new(line).starts_with("quarantine")),
                    "no quarantined artifact to preserve: {artifacts_before:?}"
                );
            }

            // Two concurrent owner commands: one close.
            let requests = (0..2)
                .map(|_| {
                    let home = fixture.coven_home.clone();
                    let route = format!("/api/v1/threads/proposals/{id}/close-outcome-unknown");
                    let body = json!({"rationale": OWNER_RATIONALE});
                    thread::spawn(move || daemon_http_request(&home, "POST", &route, Some(&body)))
                })
                .collect::<Vec<_>>();
            let mut replies = Vec::new();
            for request in requests {
                let (status, body) = request
                    .join()
                    .map_err(|_| anyhow::anyhow!("owner command thread panicked"))??;
                replies.push((status, serde_json::from_str::<Value>(&body)?));
            }
            anyhow::ensure!(replies.iter().all(|(status, _)| *status == 200), "{replies:?}");
            anyhow::ensure!(
                replies.iter().filter(|(_, body)| body["idempotent"] == false).count() == 1,
                "{replies:?}"
            );
            let closed = outcome_unknown_rows(fixture, &id)?;
            anyhow::ensure!(closed.len() == 1, "expected exactly one close: {closed:?}");
            let audit_id = replies[0].1["auditId"].clone();
            anyhow::ensure!(replies.iter().all(|(_, body)| body["auditId"] == audit_id));
            anyhow::ensure!(intent_rows(fixture, &id)? == intents_before, "the intent row changed");
            anyhow::ensure!(
                fs::read(fixture.workspace.join(FORMAT_PATH))? == target_before,
                "the owner close touched the target"
            );
            anyhow::ensure!(
                retained_artifacts(fixture, &id)? == artifacts_before,
                "the owner close moved or changed a retained artifact"
            );
            let closed_state = state(fixture)?;

            // A repeat, a restart and further scheduler passes add nothing.
            let repeat = owner_close_outcome_unknown(fixture, &id, &json!({"rationale": OWNER_RATIONALE}))?;
            anyhow::ensure!(
                repeat.status == 200 && repeat.body["idempotent"] == true && repeat.body["auditId"] == audit_id,
                "{repeat:?}"
            );
            let other = owner_close_outcome_unknown(fixture, &id, &json!({"rationale": "another request"}))?;
            anyhow::ensure!(other.status == 409, "{other:?}");
            anyhow::ensure!(
                retained_artifacts(fixture, &id)? == artifacts_before,
                "a repeated owner close moved or changed a retained artifact"
            );
            fixture.restart_daemon()?;
            tick_scheduler(fixture, capability)?;
            tick_scheduler(fixture, capability)?;
            let after_restart = owner_close_outcome_unknown(fixture, &id, &json!({"rationale": OWNER_RATIONALE}))?;
            anyhow::ensure!(
                after_restart.status == 200 && after_restart.body["idempotent"] == true,
                "{after_restart:?}"
            );
            anyhow::ensure!(outcome_unknown_rows(fixture, &id)?.len() == 1);
            anyhow::ensure!(intent_rows(fixture, &id)? == intents_before);
            anyhow::ensure!(fs::read(fixture.workspace.join(FORMAT_PATH))? == target_before);
            anyhow::ensure!(
                retained_artifacts(fixture, &id)? == artifacts_before,
                "a restart after the owner close moved or changed a retained artifact"
            );
            let census_after = census(fixture, &id, "owner-closed", "typed_terminal_recorded")?;
            anyhow::ensure!(
                census_after["closeReason"]
                    == json!(coven_threads_core::WindowCloseReason::RecoveryUnresolved.tag()),
                "{census_after}"
            );
            anyhow::ensure!(
                state(fixture)?["audit_rows"] == closed_state["audit_rows"],
                "a repeat or restart changed the ledger"
            );
            let closed_store = retain_store(fixture, "owner-closed")?;
            write_evidence(
                fixture,
                "owner-close",
                &json!({
                    "provenance": "supported_owner_ipc_daemon_intake_and_real_scheduler_interruption",
                    "replies": replies.iter().map(|(status, body)| json!({"status": status, "body": body})).collect::<Vec<_>>(),
                    "close_rows": outcome_unknown_rows(fixture, &id)?,
                    "intent_rows": intent_rows(fixture, &id)?,
                    "target_sha256": hex_bytes(&Sha256::digest(&target_before)),
                    "held_store": held_store.file_name().map(|name| name.to_string_lossy().into_owned()),
                    "closed_store": closed_store.file_name().map(|name| name.to_string_lossy().into_owned()),
                    "state": state(fixture)?,
                }),
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

// #1951 review M6: every journey above starts from a store this daemon
// created. Here the held interrupted apply is real, and the store is then put
// back into the exact v0.2.0 shape with Threads' own rollback before the
// daemon opens it again. That models a store left by the previous daemon; a
// run against a separately built previous binary is the review's probe P1.
#[test]
fn audit_lifecycle_owner_closes_a_held_window_after_a_v020_store_upgrade() -> Result<()> {
    run_lifecycle_journey(
        "audit-lifecycle-owner-close-upgraded-store",
        |fixture, capability| {
            let id = held_interrupted_apply(fixture, capability, false)?;
            let rows_before = all_audit_columns(fixture)?;
            let replay_before = state(fixture)?["window_replay_copies"].clone();
            let artifacts_before = retained_artifacts(fixture, &id)?;
            let intents_before = intent_rows(fixture, &id)?;
            let target_before = fs::read(fixture.workspace.join(FORMAT_PATH))?;
            anyhow::ensure!(intents_before.len() == 1);
            // The comparisons below must have something to lose.
            anyhow::ensure!(
                replay_before.as_array().is_some_and(|copies| !copies.is_empty()),
                "no replay copy to carry through the upgrade: {replay_before}"
            );
            anyhow::ensure!(
                !artifacts_before.is_empty(),
                "no retained artifact to carry through the upgrade"
            );

            fixture.stop_daemon()?;
            let schema_state = |fixture: &ThreadsFixture| -> Result<String> {
                Ok(fixture.store()?.query_row(
                    coven_threads_core::WARD_AUDIT_SCHEMA_STATE_SQL,
                    [],
                    |row| row.get(0),
                )?)
            };
            anyhow::ensure!(
                schema_state(fixture)? == coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030
            );
            {
                // The rollback rebuilds ward_audit, which a replay copy may
                // reference, so it runs as the migrations do: foreign keys
                // off around its own transaction.
                let conn = fixture.store()?;
                conn.execute_batch("PRAGMA foreign_keys = OFF")?;
                conn.execute_batch(coven_threads_core::WARD_AUDIT_ROLLBACK_V030_SQL)?;
                conn.execute_batch("PRAGMA foreign_keys = ON")?;
            }
            anyhow::ensure!(
                schema_state(fixture)? == coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V020,
                "the rollback did not leave an exact v0.2.0 store"
            );
            let rolled_back: i64 =
                fixture
                    .store()?
                    .query_row("SELECT COUNT(*) FROM ward_audit", [], |row| row.get(0))?;
            anyhow::ensure!(usize::try_from(rolled_back)? == rows_before.len());
            let v020_store = retain_store(fixture, "owner-close-upgrade-v020")?;

            // The daemon opens the v0.2.0 store and upgrades it in place.
            fixture.start_daemon()?;
            anyhow::ensure!(
                schema_state(fixture)? == coven_threads_core::WARD_AUDIT_SCHEMA_STATE_CURRENT_V030,
                "the daemon did not upgrade the store"
            );
            anyhow::ensure!(
                all_audit_columns(fixture)? == rows_before,
                "the upgrade changed a ledger row"
            );
            anyhow::ensure!(
                state(fixture)?["window_replay_copies"] == replay_before,
                "the upgrade changed a replay copy"
            );
            let violations: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM pragma_foreign_key_check",
                [],
                |row| row.get(0),
            )?;
            anyhow::ensure!(violations == 0, "{violations} foreign-key violations after upgrade");

            // Still held, and still only the owner can end it.
            tick_scheduler(fixture, capability)?;
            tick_scheduler(fixture, capability)?;
            anyhow::ensure!(
                outcome_unknown_rows(fixture, &id)?.is_empty(),
                "an outcome-unknown close appeared without the owner command"
            );
            census(fixture, &id, "owner-close-upgraded-held", "unprovable_apply")?;

            let closed =
                owner_close_outcome_unknown(fixture, &id, &json!({"rationale": OWNER_RATIONALE}))?;
            anyhow::ensure!(
                closed.status == 200 && closed.body["idempotent"] == false,
                "{closed:?}"
            );
            let repeat =
                owner_close_outcome_unknown(fixture, &id, &json!({"rationale": OWNER_RATIONALE}))?;
            anyhow::ensure!(
                repeat.status == 200
                    && repeat.body["idempotent"] == true
                    && repeat.body["auditId"] == closed.body["auditId"],
                "{repeat:?}"
            );
            fixture.restart_daemon()?;
            tick_scheduler(fixture, capability)?;
            anyhow::ensure!(outcome_unknown_rows(fixture, &id)?.len() == 1);
            let rows_after = all_audit_columns(fixture)?;
            anyhow::ensure!(
                rows_after.len() == rows_before.len() + 1
                    && rows_after[..rows_before.len()] == rows_before[..],
                "the close changed an earlier ledger row"
            );
            anyhow::ensure!(intent_rows(fixture, &id)? == intents_before);
            anyhow::ensure!(fs::read(fixture.workspace.join(FORMAT_PATH))? == target_before);
            anyhow::ensure!(
                retained_artifacts(fixture, &id)? == artifacts_before,
                "the upgrade or the close moved or changed a retained artifact"
            );
            let census_after =
                census(fixture, &id, "owner-close-upgraded-closed", "typed_terminal_recorded")?;
            anyhow::ensure!(
                census_after["closeReason"]
                    == json!(coven_threads_core::WindowCloseReason::RecoveryUnresolved.tag()),
                "{census_after}"
            );
            write_evidence(
                fixture,
                "owner-close-upgraded-store",
                &json!({
                    "provenance": "real_interrupted_apply_then_threads_rollback_to_exact_v020_then_daemon_upgrade",
                    "v020_store": v020_store.file_name().map(|name| name.to_string_lossy().into_owned()),
                    "rows_before_rollback": rows_before.len(),
                    "close": closed.body,
                    "repeat": repeat.body,
                    "close_rows": outcome_unknown_rows(fixture, &id)?,
                    "state": state(fixture)?,
                }),
            )?;
            Ok(())
        },
    )
}

#[test]
fn lost_window_envelope_remains_vetoable_before_deadline() -> Result<()> {
    run_lifecycle_journey("lost-window-owner-veto", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(&pending)?;
        census(fixture, &id, "missing", "orphaned_opening")?;
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        let listing = fixture.request("GET", "/api/v1/threads/proposals", None)?;
        anyhow::ensure!(
            listing.body["proposals"]
                .as_array()
                .context("proposal list")?
                .iter()
                .any(|p| p["proposalId"] == id),
            "owner cannot see the opened proposal after its pending file disappeared"
        );
        let payload = proposal_decision_payload(fixture, &id, "Owner veto after restart")?;
        let reply = fixture.request(
            "POST",
            &format!("/api/v1/threads/proposals/{id}/reject"),
            Some(&payload),
        )?;
        anyhow::ensure!(reply.status == 200, "{reply:?}");
        for label in ["restart-one", "restart-two"] {
            fixture.restart_daemon()?;
            advance_clock_to_offset(fixture, capability, 7200)?;
            tick_scheduler(fixture, capability)?;
            tick_scheduler(fixture, capability)?;
            assert_window_terminal(fixture, &id, "proposal_vetoed", "vetoed", Value::Null)?;
            census(fixture, &id, label, "typed_terminal_recorded")?;
            anyhow::ensure!(
                fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
            );
            let applies: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(applies == 0);
            let retained: bool = fixture.store()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM coven_window_replay WHERE proposal_id=?1)",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(!retained, "terminal retained staged contents");
        }
        Ok(())
    })
}

#[test]
fn lost_window_never_uses_elapsed_time_as_write_authority() -> Result<()> {
    for (case, past_deadline, corrupt) in [
        ("restored-without-veto", false, false),
        ("lost-after-deadline", true, false),
        ("wrong-replay-bytes", false, true),
    ] {
        run_lifecycle_journey(case, |fixture, capability| {
            let (id, pending) = open(fixture, capability)?;
            if past_deadline {
                advance_clock_to_offset(fixture, capability, 3601)?;
            }
            fixture.stop_daemon()?;
            let original = fs::read(&pending)?;
            fs::remove_file(&pending)?;
            let saved: Vec<u8> = fixture.store()?.query_row(
                "SELECT r.envelope FROM coven_window_replay r JOIN ward_audit a ON a.id=r.submission_id
                 WHERE r.proposal_id=?1 AND a.proposal_id=?1 AND a.event_type='proposal_submitted'
                   AND json_extract(a.detail,'$.windowReplayV1')=?2",
                rusqlite::params![id,hex_bytes(&Sha256::digest(&original))], |r| r.get(0))?;
            anyhow::ensure!(saved == original);
            if corrupt {
                // Valid JSON with the wrong bytes must fail the receipt digest.
                let mut altered = original;
                altered.push(b' ');
                fixture.store()?.execute(
                    "UPDATE coven_window_replay SET envelope=?1 WHERE proposal_id=?2",
                    rusqlite::params![altered, id],
                )?;
            }
            fixture.start_daemon()?;
            let review =
                fixture.request("GET", &format!("/api/v1/threads/proposals/{id}"), None)?;
            let restored = !corrupt;
            anyhow::ensure!(
                review.status == if restored { 200 } else { 404 },
                "{review:?}"
            );
            if restored {
                anyhow::ensure!(fs::read(&pending)? == saved);
                anyhow::ensure!(
                    review.body["proposal"]["automaticSettlementBlockedReason"]
                        == "proposal-window-visibility-interrupted"
                );
            }
            advance_clock_to_offset(fixture, capability, 7200)?;
            for label in ["first-restart", "second-restart"] {
                fixture.restart_daemon()?;
                tick_scheduler(fixture, capability)?;
                tick_scheduler(fixture, capability)?;
                let w = census(
                    fixture,
                    &id,
                    label,
                    if restored {
                        "open_unverified"
                    } else {
                        "orphaned_opening"
                    },
                )?;
                anyhow::ensure!(
                    w["terminalRows"] == json!([]) && w["applyIntentRows"] == json!([])
                );
                anyhow::ensure!(
                    fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
                );
                let applies: i64 = fixture.store()?.query_row("SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'", [&id], |r| r.get(0))?;
                anyhow::ensure!(applies == 0);
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn recovered_window_records_deadline_replay_divergence_once() -> Result<()> {
    run_lifecycle_journey("recovered-deadline-divergence", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        let changed = format!("{FORMAT_BEFORE} ");
        fs::write(fixture.workspace.join(FORMAT_PATH), &changed)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        for label in ["deadline", "repeat"] {
            tick_scheduler(fixture, capability)?;
            assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
            census(fixture, &id, label, "typed_terminal_recorded")?;
            anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == changed);
            fixture.restart_daemon()?;
        }
        Ok(())
    })
}

#[test]
fn restored_opening_allows_explicit_owner_supersession_after_deadline() -> Result<()> {
    for outcome in ["veto", "apply", "diverge"] {
        run_lifecycle_journey(
            &format!("restored-supersession-{outcome}"),
            |fixture, capability| {
                let (original, pending) = open(fixture, capability)?;
                fixture.stop_daemon()?;
                fs::remove_file(pending)?;
                fixture.start_daemon()?;
                advance_clock_to_offset(fixture, capability, 7200)?;
                tick_scheduler(fixture, capability)?;
                let held = census(fixture, &original, "held", "open_unverified")?;
                anyhow::ensure!(
                    held["terminalRows"] == json!([]) && held["applyIntentRows"] == json!([])
                );
                let route = format!("/api/v1/threads/proposals/{original}/reject");
                let veto = proposal_decision_payload(fixture, &original, "Late ordinary veto")?;
                let late_veto = fixture.request("POST", &route, Some(&veto))?;
                anyhow::ensure!(late_veto.status == 409 && late_veto.body["why"] == "proposal-veto-window-closed");
                let intake = json!({
                    "edits": [{"target": FORMAT_PATH, "contents": FORMAT_AFTER}],
                    "freshIntakeFor": {"proposalId": original, "expectedRevision": veto["expectedRevision"]}
                });
                let intake_route = "/api/v1/familiars/sage/edits";
                let fresh = fixture.request("POST", intake_route, Some(&intake))?;
                anyhow::ensure!(fresh.status == 202, "{fresh:?}");
                let replacement = fresh.body["proposalId"].as_str().context("fresh proposal ID")?;
                anyhow::ensure!(replacement != original);
                tick_scheduler(fixture, capability)?;
                fixture.restart_daemon()?;
                let resume = fixture.request("POST", intake_route, Some(&intake))?;
                anyhow::ensure!(resume.status == 202 && resume.body["idempotent"] == true && resume.body["proposalId"] == replacement);
                let mut request =
                    proposal_decision_payload(fixture, &original, "Owner selects fresh intake")?;
                request["replacementProposalId"] = json!(replacement);
                request["replacementProposalRevision"] =
                    proposal_decision_payload(fixture, replacement, "")?["expectedRevision"]
                        .clone();
                if outcome == "veto" {
                    use std::io::{BufRead, BufReader, Write};
                    use std::net::{TcpListener, TcpStream};
                    fixture.stop_daemon()?;
                    let port = TcpListener::bind("127.0.0.1:0")?;
                    let address = port.local_addr()?;
                    drop(port);
                    fixture.start_owned_daemon_with_transport(Some(address), |daemon, home| daemon.wait_for_health(home))?;
                    let observation = match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
                        Ok(mut stream) => {
                            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                            stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                            let body = serde_json::to_string(&request)?;
                            write!(stream, "POST {route} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
                            let mut status = String::new();
                            BufReader::new(stream).read_line(&mut status)?;
                            let code = status.split_whitespace().nth(1);
                            anyhow::ensure!(matches!(code, Some("401" | "403")), "unexpected unauthenticated response: {status}");
                            json!({"transport":"tcp", "http_status":code})
                        }
                        // The Windows daemon serves the owner-only named pipe and has no TCP listener.
                        #[cfg(windows)]
                        Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                            let listed = proposal_decision_payload(fixture, &original, "")?;
                            anyhow::ensure!(listed["expectedRevision"] == request["expectedRevision"]);
                            json!({"transport":"tcp", "connection":"refused", "owner_pipe_revision_matches":true})
                        }
                        Err(e) => return Err(e.into()),
                    };
                    write_evidence(fixture, "unauthenticated-transport", &observation)?;
                    let untouched = census_with_count(fixture, &original, "unauthenticated", "open_unverified", 2)?;
                    anyhow::ensure!(untouched["terminalRows"] == json!([]) && untouched["applyIntentRows"] == json!([]));
                }
                let close = fixture.request("POST", &route, Some(&request))?;
                anyhow::ensure!(
                    close.status == 200 && close.body["decision"] == "superseded",
                    "owner supersession after interrupted visibility: {close:?}"
                );
                fixture.restart_daemon()?;
                let retry = fixture.request("POST", &route, Some(&request))?;
                anyhow::ensure!(retry.status == 200 && retry.body["idempotent"] == true);
                let mut conflicting = request.clone();
                conflicting["replacementProposalId"] = json!(Uuid::new_v4());
                let refused = fixture.request("POST", &route, Some(&conflicting))?;
                anyhow::ensure!(refused.status == 409, "conflicting replacement retry: {refused:?}");
                let (actor, linked_id, linked_revision): (String, Option<String>, Option<String>) =
                    fixture.store()?.query_row("SELECT approver, json_extract(detail,'$.replacementProposalId'), json_extract(detail,'$.replacementProposalRevision') FROM ward_audit WHERE proposal_id=?1 AND decision='superseded'", [&original], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                anyhow::ensure!(actor == "owner:local-ipc", "unexpected supersession approver {actor}");
                anyhow::ensure!(linked_id.as_deref() == Some(replacement) && linked_revision.as_deref() == request["replacementProposalRevision"].as_str(), "supersession receipt must identify its replacement");
                advance_clock_to_offset(fixture, capability, 10799)?;
                tick_scheduler(fixture, capability)?;
                anyhow::ensure!(
                    fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
                );
                let (event, reason, replay, bytes) = match outcome {
                    "veto" => {
                        let veto = proposal_decision_payload(fixture, replacement, "Owner veto")?;
                        let response = fixture.request(
                            "POST",
                            &format!("/api/v1/threads/proposals/{replacement}/reject"),
                            Some(&veto),
                        )?;
                        anyhow::ensure!(response.status == 200, "{response:?}");
                        ("proposal_vetoed", "vetoed", Value::Null, FORMAT_BEFORE)
                    }
                    "diverge" => {
                        fs::write(
                            fixture.workspace.join(FORMAT_PATH),
                            "Synthetic intervening change",
                        )?;
                        (
                            "proposal_rejected",
                            "evidence_diverged",
                            json!(false),
                            "Synthetic intervening change",
                        )
                    }
                    _ => ("proposal_approved", "applied", json!(true), FORMAT_AFTER),
                };
                advance_clock_to_offset(fixture, capability, 10801)?;
                tick_scheduler(fixture, capability)?;
                fixture.restart_daemon()?;
                tick_scheduler(fixture, capability)?;
                assert_window_terminal(
                    fixture,
                    &original,
                    "proposal_rejected",
                    "superseded",
                    Value::Null,
                )?;
                assert_window_terminal(fixture, replacement, event, reason, replay)?;
                census_with_count(
                    fixture,
                    &original,
                    "original-terminal",
                    "typed_terminal_recorded",
                    2,
                )?;
                census_with_count(
                    fixture,
                    replacement,
                    "replacement-terminal",
                    "typed_terminal_recorded",
                    2,
                )?;
                anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == bytes);
                let resumed = fixture.request("POST", intake_route, Some(&intake))?;
                anyhow::ensure!(resumed.status == 202 && resumed.body["proposalId"] == replacement && resumed.body["idempotent"] == true);
                let (submissions, old_writes, new_writes): (i64, i64, i64) = fixture.store()?.query_row(
                    "SELECT SUM(event_type='proposal_submitted'), SUM(event_type='apply_audit' AND proposal_id=?1), SUM(event_type='apply_audit' AND proposal_id=?2) FROM ward_audit",
                    rusqlite::params![original, replacement], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                anyhow::ensure!((submissions, old_writes, new_writes) == (2, 0, i64::from(outcome == "apply")));
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
fn restored_opening_requires_fresh_intake_after_original_deadline() -> Result<()> {
    run_lifecycle_journey("restored-replacement-predates-deadline", |fixture, capability| {
        let (original, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 3500)?;
        let fresh = submit_output_auto(fixture)?;
        let replacement = fresh["proposalId"].as_str().context("replacement ID")?;
        tick_scheduler(fixture, capability)?;
        advance_clock_to_offset(fixture, capability, 3601)?;
        tick_scheduler(fixture, capability)?;
        let mut request = proposal_decision_payload(fixture, &original, "Previously staged candidate")?;
        request["replacementProposalId"] = json!(replacement);
        request["replacementProposalRevision"] =
            proposal_decision_payload(fixture, replacement, "")?["expectedRevision"].clone();
        let response = fixture.request("POST", &format!("/api/v1/threads/proposals/{original}/reject"), Some(&request))?;
        anyhow::ensure!(response.status == 409, "already-running window accepted as fresh: {response:?}");
        let held = census_with_count(fixture, &original, "stale-replacement", "open_unverified", 2)?;
        anyhow::ensure!(held["terminalRows"] == json!([]) && held["applyIntentRows"] == json!([]));
        Ok(())
    })
}

#[test]
fn fresh_intake_retry_after_missing_reply_returns_the_same_replacement() -> Result<()> {
    run_lifecycle_journey("restored-fresh-intake-lost-reply", |fixture, capability| {
        let (original, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        tick_scheduler(fixture, capability)?;
        let revision = proposal_decision_payload(fixture, &original, "")?["expectedRevision"].clone();
        let payload = json!({"edits":[{"target":FORMAT_PATH,"contents":FORMAT_AFTER}],
            "freshIntakeFor":{"proposalId":original,"expectedRevision":revision}});
        let route = "/api/v1/familiars/sage/edits";
        let mut different = payload.clone();
        different["edits"][0]["contents"] = json!("Different requested bytes");
        let mismatch = fixture.request("POST", route, Some(&different))?;
        anyhow::ensure!(mismatch.status == 409 && mismatch.body["why"] == "fresh-intake-original-mismatch", "{mismatch:?}");
        let first = fixture.request("POST", route, Some(&payload))?;
        anyhow::ensure!(first.status == 202, "{first:?}");
        fixture.restart_daemon()?;
        let retried = fixture.request("POST", route, Some(&payload))?;
        anyhow::ensure!(retried.status == 202 && retried.body["proposalId"] == first.body["proposalId"] && retried.body["idempotent"] == true, "intake retry created a second replacement: first={first:?}, retry={retried:?}");
        let replacement = first.body["proposalId"].as_str().context("replacement id")?;
        anyhow::ensure!(replacement != original);
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        // Retrying intake does not supersede the held original or tick the replacement.
        let held: bool = fixture.store()?.query_row(
            "SELECT visibility_interrupted FROM coven_window_replay WHERE proposal_id=?1",
            [&original], |row| row.get(0),
        )?;
        anyhow::ensure!(held, "the original lost its visibility hold");
        let submissions: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_submitted'",
            [replacement], |row| row.get(0),
        )?;
        anyhow::ensure!(submissions == 1, "the retry must reuse one submission");
        assert_retained_pending(fixture, &original, "open_unverified", 0)?;
        write_evidence(fixture, "retry", &json!({
            "original": original, "visibility_interrupted": held,
            "replacement": replacement, "retry": retried.body,
        }))?;
        Ok(())
    })
}


#[cfg(unix)]
#[test]
fn recovered_window_holds_when_before_bytes_temporarily_unreadable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    run_lifecycle_journey("restored-transient-read", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        fixture.start_daemon()?;
        let review = fixture.request("GET", &format!("/api/v1/threads/proposals/{id}"), None)?;
        anyhow::ensure!(review.status == 200);
        anyhow::ensure!(review.body["proposal"]["automaticSettlementBlockedReason"] == "proposal-window-visibility-interrupted");
        let target = fixture.workspace.join(FORMAT_PATH);
        let original_permissions = fs::metadata(&target)?.permissions();
        fs::set_permissions(&target, fs::Permissions::from_mode(0))?;
        let tick = (|| -> Result<()> {
            anyhow::ensure!(fs::read(&target).unwrap_err().kind() == std::io::ErrorKind::PermissionDenied);
            advance_clock_to_offset(fixture, capability, 7200)?;
            tick_scheduler(fixture, capability)?;
            Ok(())
        })();
        fs::set_permissions(&target, original_permissions)?;
        tick?;
        for label in ["after-read-failure", "after-restart"] {
            let w = census(fixture, &id, label, "open_unverified")?;
            anyhow::ensure!(w["terminalRows"] == json!([]) && w["applyIntentRows"] == json!([]));
            anyhow::ensure!(fs::read_to_string(&target)? == FORMAT_BEFORE);
            fixture.restart_daemon()?;
            tick_scheduler(fixture, capability)?;
        }
        Ok(())
    })
}

#[test]
fn post_marker_audit_only_orphan_closes_once_after_deadline() -> Result<()> {
    run_lifecycle_journey("post-marker-audit-only-orphan", |fixture, capability| {
        // A fresh daemon-owned store must establish the durability boundary before intake.
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        let deleted = fixture.store()?.execute(
            "DELETE FROM coven_window_replay WHERE proposal_id=?1",
            [&id],
        )?;
        anyhow::ensure!(deleted == 1);
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        let before = census(fixture, &id, "before-deadline", "orphaned_opening")?;
        anyhow::ensure!(before["terminalRows"] == json!([]));
        advance_clock_to_offset(fixture, capability, 7200)?;
        let mut settled = None;
        for label in ["deadline", "after-first-restart", "after-second-restart"] {
            if settled.is_some() {
                fixture.restart_daemon()?;
            }
            tick_scheduler(fixture, capability)?;
            let window = census(fixture, &id, label, "typed_terminal_recorded")?;
            anyhow::ensure!(window["applyIntentRows"] == json!([]));
            assert_window_terminal(fixture, &id, "proposal_rejected", "revalidation_failed", json!(false))?;
            anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
            let applies: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(applies == 0, "orphan settlement recorded an applied write");
            let observed = state(fixture)?;
            if let Some(first) = &settled {
                anyhow::ensure!(&observed == first, "restart changed settled authority or effects");
            } else {
                settled = Some(observed);
            }
        }
        Ok(())
    })
}

#[test]
fn post_marker_duplicate_opening_remains_an_integrity_incident() -> Result<()> {
    run_lifecycle_journey("post-marker-duplicate-opening", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::remove_file(pending)?;
        let conn = fixture.store()?;
        anyhow::ensure!(conn.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1", [&id])? == 1);
        let copied = conn.execute(
            "INSERT INTO ward_audit (event_type, proposal_id, familiar_id, ward_hash,
                decision, files_touched, channel, submitted_at, decided_at, detail)
             SELECT event_type, proposal_id, familiar_id, ward_hash, decision,
                files_touched, channel, submitted_at, decided_at, detail FROM ward_audit
             WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
            [&id],
        )?;
        anyhow::ensure!(copied == 1);
        drop(conn);
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        for label in ["deadline", "restart"] {
            tick_scheduler(fixture, capability)?;
            let window = census(fixture, &id, label, "inconsistent_history")?;
            anyhow::ensure!(window["issues"] == json!(["multiple_openings"]));
            anyhow::ensure!(window["terminalRows"] == json!([]));
            anyhow::ensure!(window["applyIntentRows"] == json!([]));
            anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
            if label == "deadline" {
                fixture.restart_daemon()?;
            }
        }
        Ok(())
    })
}

// #1899 (criterion-4 option A): a quarantined, post-marker window with no
// apply intent and no retained claim. After the original deadline recovery
// closes it only where it can show that nothing was written, holds it where
// its evidence still replays (the owner restore path, #1900) or where it
// cannot decide, and leaves every quarantined file where it is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum QuarantinedEvidence {
    /// The bound replay copy is intact and the target is unchanged.
    Replays,
    /// The target changed after the opening: the replay diverges.
    Diverged,
    /// The bound replay copy is gone, so the evidence cannot be produced.
    NotProducible,
    /// As `NotProducible`, plus an apply intent row: a write may have started.
    ApplyIntent,
    /// As `NotProducible`, plus a quarantined claim still in its applying
    /// state: a write may have started.
    ApplyingSidecar,
    /// As `Diverged`, but the target cannot be read at the deadline.
    #[cfg(unix)]
    TransientRead,
    /// As `NotProducible`, plus a quarantined claim that cannot be parsed:
    /// it cannot show that it carried no applying state.
    MalformedClaim,
    /// The quarantined item is the intact staged body, but the bound replay
    /// record is gone, so its authority cannot be proven.
    IntactWithoutRecord,
    /// Only an untrusted name remains and the bound replay copy is gone.
    Untrusted,
    /// Only an untrusted name remains, the bound replay copy is intact and the
    /// target changed: the copy diverges and restore refuses it, so the window
    /// closes, as `Diverged` (#2169).
    UntrustedDiverged,
}

fn quarantined_window_case(name: &str, evidence: QuarantinedEvidence) -> Result<()> {
    use QuarantinedEvidence as E;
    run_lifecycle_journey(name, |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        let intact = fs::read(&pending)?;
        fs::write(&pending, "not a valid proposal")?;
        let target = fixture.workspace.join(FORMAT_PATH);
        let changed = format!("{FORMAT_BEFORE} ");
        let mut quarantined_claim = None;
        match evidence {
            E::Replays => {}
            E::Diverged | E::UntrustedDiverged => fs::write(&target, &changed)?,
            #[cfg(unix)]
            E::TransientRead => fs::write(&target, &changed)?,
            E::NotProducible
            | E::ApplyIntent
            | E::ApplyingSidecar
            | E::MalformedClaim
            | E::IntactWithoutRecord
            | E::Untrusted => {
                let deleted = fixture.store()?.execute(
                    "DELETE FROM coven_window_replay WHERE proposal_id=?1",
                    [&id],
                )?;
                anyhow::ensure!(deleted == 1);
            }
        }
        let untrusted = matches!(evidence, E::Untrusted | E::UntrustedDiverged);
        if untrusted {
            // An unknown suffix is never authoritative (census: untrusted).
            fs::rename(&pending, pending.with_extension("json.partial"))?;
        }
        if evidence == E::ApplyIntent {
            // Explicit corrupt-history injection, as in `corrupt_case`.
            fixture.store()?.execute(
                "INSERT INTO ward_audit (event_type, proposal_id, familiar_id, ward_hash,
                 decision, files_touched, submitted_at, decided_at)
                 SELECT 'validation_verdict', proposal_id, familiar_id, ward_hash,
                 'proposal-apply-intent', files_touched, submitted_at, decided_at
                 FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
                [&id],
            )?;
        }
        let quarantine = fixture.coven_home.join("pending/quarantine");
        let name = pending
            .file_name()
            .and_then(|name| name.to_str())
            .context("pending file name")?
            .to_owned();
        if matches!(evidence, E::ApplyingSidecar | E::MalformedClaim) {
            fs::create_dir_all(&quarantine)?;
            let claim = quarantine.join(format!(
                "{name}.approve.deciding.invalid.{}",
                Uuid::new_v4()
            ));
            let body: &[u8] = if evidence == E::ApplyingSidecar {
                br#"{"decisionState":{"phase":"applying"}}"#
            } else {
                b"not a valid proposal"
            };
            fs::write(&claim, body)?;
            quarantined_claim = Some(claim);
        }
        if evidence == E::IntactWithoutRecord {
            fs::create_dir_all(&quarantine)?;
            fs::write(
                quarantine.join(format!("{name}.submission-receipt.{}", Uuid::new_v4())),
                &intact,
            )?;
            fs::remove_file(&pending)?;
        }
        write_evidence(
            fixture,
            "corruption",
            &json!({
                "opening_provenance": "supported_owner_ipc_daemon_intake",
                "mutation_provenance": "synthetic_corruption_while_owned_daemon_stopped",
                "state": state(fixture)?,
            }),
        )?;
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        anyhow::ensure!(!pending.exists(), "the malformed pending file was not quarantined");
        let held_class = if evidence == E::ApplyIntent {
            "unprovable_apply"
        } else if untrusted {
            "untrusted_artifacts"
        } else {
            "quarantined_opening"
        };
        let quarantined = retained_artifacts(fixture, &id)?;
        anyhow::ensure!(
            quarantined.iter().any(|line| if untrusted {
                line.contains(".json.partial")
            } else {
                Path::new(line).starts_with("quarantine")
            }),
            "no damaged artifact retained: {quarantined:?}"
        );
        // Never before the deadline, across a restart.
        for (label, offset) in [("quarantined", 60), ("before-deadline", 3599)] {
            advance_clock_to_offset(fixture, capability, offset)?;
            tick_scheduler(fixture, capability)?;
            let window = census(fixture, &id, label, held_class)?;
            anyhow::ensure!(window["terminalRows"] == json!([]), "closed before the deadline");
            fixture.restart_daemon()?;
        }
        advance_clock_to_offset(fixture, capability, 7200)?;
        #[cfg(unix)]
        if evidence == E::TransientRead {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(&target)?.permissions();
            fs::set_permissions(&target, fs::Permissions::from_mode(0o0))?;
            let tick = (|| -> Result<()> {
                anyhow::ensure!(
                    fs::read(&target).unwrap_err().kind() == std::io::ErrorKind::PermissionDenied
                );
                tick_scheduler(fixture, capability)?;
                tick_scheduler(fixture, capability)?;
                Ok(())
            })();
            fs::set_permissions(&target, original)?;
            tick?;
            let window = census(fixture, &id, "transient-read", held_class)?;
            anyhow::ensure!(window["terminalRows"] == json!([]), "closed on a transient read failure");
        }
        let expected = match evidence {
            E::Diverged | E::UntrustedDiverged => Some("evidence_diverged"),
            #[cfg(unix)]
            E::TransientRead => Some("evidence_diverged"),
            E::NotProducible | E::Untrusted => Some("revalidation_failed"),
            E::Replays
            | E::ApplyIntent
            | E::ApplyingSidecar
            | E::MalformedClaim
            | E::IntactWithoutRecord => None,
        };
        let bytes = if matches!(expected, Some("evidence_diverged")) {
            changed.clone()
        } else {
            FORMAT_BEFORE.to_owned()
        };
        let mut settled = None;
        for label in ["deadline", "after-first-restart", "after-second-restart"] {
            if settled.is_some() {
                fixture.restart_daemon()?;
            }
            tick_scheduler(fixture, capability)?;
            tick_scheduler(fixture, capability)?;
            let window = match expected {
                Some(reason) => {
                    assert_window_terminal(fixture, &id, "proposal_rejected", reason, json!(false))?;
                    census(fixture, &id, label, "typed_terminal_recorded")?
                }
                None => {
                    let window = census(fixture, &id, label, held_class)?;
                    anyhow::ensure!(window["terminalRows"] == json!([]), "recovery closed a held window");
                    window
                }
            };
            anyhow::ensure!(
                window["applyIntentRows"].as_array().map(Vec::len)
                    == Some(usize::from(evidence == E::ApplyIntent))
            );
            anyhow::ensure!(outcome_unknown_rows(fixture, &id)?.is_empty(), "recovery wrote the owner's close");
            anyhow::ensure!(fs::read_to_string(&target)? == bytes);
            let applies: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='apply_audit'",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(applies == 0, "recovery recorded an applied write");
            anyhow::ensure!(
                retained_artifacts(fixture, &id)? == quarantined,
                "recovery consumed or changed quarantined evidence"
            );
            if let Some(claim) = &quarantined_claim {
                anyhow::ensure!(claim.exists());
            }
            let observed = state(fixture)?;
            if let Some(first) = &settled {
                anyhow::ensure!(&observed == first, "restart changed settled authority or effects");
            } else {
                settled = Some(observed);
            }
        }
        Ok(())
    })
}

#[test]
fn quarantined_window_with_replayable_evidence_is_held_for_owner_restore() -> Result<()> {
    quarantined_window_case("quarantined-replays-held", QuarantinedEvidence::Replays)
}

#[test]
fn quarantined_window_with_diverged_replay_closes_once_after_deadline() -> Result<()> {
    quarantined_window_case("quarantined-diverged", QuarantinedEvidence::Diverged)
}

#[test]
fn quarantined_window_without_producible_evidence_closes_once_after_deadline() -> Result<()> {
    quarantined_window_case("quarantined-not-producible", QuarantinedEvidence::NotProducible)
}

#[test]
fn quarantined_window_with_an_apply_intent_is_never_closed_by_recovery() -> Result<()> {
    quarantined_window_case("quarantined-apply-intent", QuarantinedEvidence::ApplyIntent)
}

#[test]
fn quarantined_window_with_an_applying_claim_is_never_closed_by_recovery() -> Result<()> {
    quarantined_window_case("quarantined-applying-claim", QuarantinedEvidence::ApplyingSidecar)
}

#[cfg(unix)]
#[test]
fn quarantined_window_holds_while_its_target_is_unreadable() -> Result<()> {
    quarantined_window_case("quarantined-transient-read", QuarantinedEvidence::TransientRead)
}

#[test]
fn untrusted_window_without_producible_evidence_closes_once_after_deadline() -> Result<()> {
    quarantined_window_case("untrusted-not-producible", QuarantinedEvidence::Untrusted)
}

#[test]
fn untrusted_window_with_diverged_replay_closes_once_after_deadline() -> Result<()> {
    quarantined_window_case("untrusted-diverged", QuarantinedEvidence::UntrustedDiverged)
}

#[test]
fn quarantined_window_with_an_unreadable_claim_is_never_closed_by_recovery() -> Result<()> {
    quarantined_window_case("quarantined-malformed-claim", QuarantinedEvidence::MalformedClaim)
}

#[test]
fn quarantined_intact_body_without_its_bound_record_is_held() -> Result<()> {
    quarantined_window_case("quarantined-intact-unbound", QuarantinedEvidence::IntactWithoutRecord)
}

// A damaged window that cannot be decided must never stop the pass: here the
// bounded artifact inventory refuses (more than 4096 entries), and a healthy
// window staged beside it still settles at its deadline.
#[test]
fn damaged_window_inventory_failure_never_blocks_a_live_window() -> Result<()> {
    run_lifecycle_journey("quarantine-inventory-overflow-liveness", |fixture, capability| {
        let (held, pending) = open(fixture, capability)?;
        fixture.stop_daemon()?;
        fs::write(&pending, "not a valid proposal")?;
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        anyhow::ensure!(!pending.exists(), "the malformed pending file was not quarantined");
        let (live, _) = open(fixture, capability)?;
        let quarantine = fixture.coven_home.join("pending/quarantine");
        for index in 0..4096 {
            fs::write(quarantine.join(format!("unattributed-{index}")), "")?;
        }
        advance_clock_to_offset(fixture, capability, 7200)?;
        tick_scheduler(fixture, capability)?;
        tick_scheduler(fixture, capability)?;
        // Settlement happened above, with the overflow present. Clear it so
        // the census in the terminal assertion can complete its report.
        for index in 0..4096 {
            fs::remove_file(quarantine.join(format!("unattributed-{index}")))?;
        }
        assert_window_terminal(fixture, &live, "proposal_approved", "applied", json!(true))?;
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_AFTER);
        let held_terminals: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1
             AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed',?2)",
            [held.as_str(), coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()],
            |row| row.get(0),
        )?;
        anyhow::ensure!(held_terminals == 0, "the undecidable damaged window was closed");
        Ok(())
    })
}

fn restore_fixture(
    fixture: &mut ThreadsFixture,
    capability: &str,
    untrusted: bool,
) -> Result<(String, PathBuf, PathBuf, Vec<u8>)> {
    let (id, pending) = open(fixture, capability)?;
    fixture.stop_daemon()?;
    let original = fs::read(&pending)?;
    let damaged = if untrusted {
        pending.with_extension("json.partial")
    } else {
        let dir = fixture.coven_home.join("pending/quarantine");
        fs::create_dir_all(&dir)?;
        dir.join(format!(
            "{}.invalid.{}",
            pending.file_name().unwrap().to_string_lossy(),
            Uuid::new_v4()
        ))
    };
    fs::rename(&pending, &damaged)?;
    fs::write(&damaged, b"never trust this body")?;
    Ok((id, pending, damaged, original))
}

fn request_restore(fixture: &mut ThreadsFixture, id: &str) -> Result<HttpResponse> {
    fixture.request(
        "POST",
        &format!("/api/v1/threads/proposals/{id}/restore"),
        Some(&json!({"rationale":"Review the verified original"})),
    )
}

#[test]
fn owner_restoration_records_each_later_publication_under_one_receipt() -> Result<()> {
    run_lifecycle_journey("restore-publication-identities", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let first = request_restore(fixture, &id)?;
        anyhow::ensure!(first.status == 200 && fs::read(&pending)? == original);
        write_evidence(fixture, "first-publication", &state(fixture)?)?;
        fs::remove_file(&pending)?;
        anyhow::ensure!(damaged.exists());
        let second = request_restore(fixture, &id)?;
        anyhow::ensure!(second.status == 200 && fs::read(&pending)? == original);
        let repeated = request_restore(fixture, &id)?;
        anyhow::ensure!(repeated.status == 409 && repeated.body["writeApplied"] == json!(false));
        let conn = fixture.store()?;
        let rows = conn.prepare(
            "SELECT publication_id,restore_receipt_id,state FROM coven_restore_publications
             WHERE proposal_id=?1 ORDER BY publication_id"
        )?.query_map([&id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, String>(2)?))
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        let receipt: i64 = conn.query_row(
            "SELECT id FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
            [&id], |row| row.get(0)
        )?;
        anyhow::ensure!(rows.len() == 2, "expected two distinct publications: {rows:?}");
        anyhow::ensure!(rows.iter().all(|(_, bound, state)| *bound == Some(receipt) && state == "durable"));
        drop(conn);
        fixture.restart_daemon()?;
        anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
        let after = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1",
            [&id], |row| row.get::<_, i64>(0)
        )?;
        anyhow::ensure!(after == 2 && fs::read(&pending)? == original);
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        write_evidence(fixture, "later-publication", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn owner_restore_replays_only_bound_bytes_and_preserves_veto() -> Result<()> {
    for (name, untrusted) in [("restore-quarantine", false), ("restore-untrusted", true)] {
        run_lifecycle_journey(name, |fixture, capability| {
            let (id, pending, damaged, original) = restore_fixture(fixture, capability, untrusted)?;
            fixture.start_daemon()?;
            #[cfg(unix)]
            {
                use std::io::{BufRead, BufReader, Write};
                use std::net::{TcpListener, TcpStream};
                fixture.stop_daemon()?;
                let port = TcpListener::bind("127.0.0.1:0")?;
                let address = port.local_addr()?;
                drop(port);
                fixture.start_owned_daemon_with_transport(Some(address), |daemon, home| {
                    daemon.wait_for_health(home)
                })?;
                let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(10))?;
                stream.set_read_timeout(Some(Duration::from_secs(10)))?;
                stream.set_write_timeout(Some(Duration::from_secs(10)))?;
                let body = json!({"rationale": OWNER_RATIONALE}).to_string();
                write!(
                    stream,
                    "POST /api/v1/threads/proposals/{id}/restore HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                let mut status = String::new();
                BufReader::new(stream).read_line(&mut status)?;
                let code = status.split_whitespace().nth(1).map(str::to_owned);
                anyhow::ensure!(
                    matches!(code.as_deref(), Some("401" | "403")),
                    "unexpected non-owner response: {status}"
                );
                write_evidence(
                    fixture,
                    "restore-non-owner",
                    &json!({"transport": "tcp", "http_status": code}),
                )?;
            }
            let route = format!("/api/v1/threads/proposals/{id}/restore");
            for bad in [
                json!({"rationale":" "}),
                json!({"rationale":"review","owner":"forged"}),
            ] {
                let response = fixture.request("POST", &route, Some(&bad))?;
                anyhow::ensure!(response.status == 400, "{response:?}");
            }
            anyhow::ensure!(!pending.exists());
            let result = request_restore(fixture, &id)?;
            anyhow::ensure!(result.status == 200, "{result:?}");
            anyhow::ensure!(fs::read(&pending)? == original);
            let audit = result.body["auditId"]
                .as_i64()
                .context("restore audit id")?;
            let count:i64 = fixture.store()?.query_row("SELECT count(*) FROM ward_audit r JOIN ward_audit o ON r.proposal_id=o.proposal_id WHERE r.id=?1 AND r.decision='proposal-restore' AND r.approver='owner:local-ipc' AND o.event_type='proposal_window_opened' AND json_extract(r.detail,'$.rationale')='Review the verified original' AND json_extract(r.detail,'$.evidenceReplayHash')=json_extract(o.detail,'$.evidence_replay_hash_hex')", [audit], |r|r.get(0))?;
            anyhow::ensure!(count == 1);
            fixture.restart_daemon()?;
            advance_clock_to_offset(fixture, capability, 3599)?;
            tick_scheduler(fixture, capability)?;
            let w = census(fixture, &id, "restored", "open_unverified")?;
            anyhow::ensure!(
                w["restoreRows"] == json!([audit])
                    && w["terminalRows"] == json!([])
                    && w["openingRows"].as_array().unwrap().len() == 1
            );
            anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
            let payload = proposal_decision_payload(fixture, &id, "Veto restored proposal")?;
            let reply = fixture.request(
                "POST",
                &format!("/api/v1/threads/proposals/{id}/reject"),
                Some(&payload),
            )?;
            anyhow::ensure!(reply.status == 200, "{reply:?}");
            fixture.restart_daemon()?;
            advance_clock_to_offset(fixture, capability, 7200)?;
            tick_scheduler(fixture, capability)?;
            anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
            assert_window_terminal(fixture, &id, "proposal_vetoed", "vetoed", Value::Null)?;
            let w = census(fixture, &id, "closed", "typed_terminal_recorded")?;
            anyhow::ensure!(
                w["restoreRows"] == json!([audit]) && w["applyIntentRows"] == json!([])
            );
            anyhow::ensure!(
                fs::read(damaged)? == b"never trust this body"
                    && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
            );
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn owner_restore_refuses_ambiguous_or_unverified_windows() -> Result<()> {
    for (case, why) in [
        ("diverged", "restore-evidence-diverged"),
        ("missing", "restore-evidence-missing"),
        ("untrusted-diverged", "restore-evidence-diverged"),
        ("untrusted-missing", "restore-evidence-missing"),
        ("untrusted-mismatch", "restore-evidence-invalid"),
        ("duplicate", "restore-history-invalid"),
        ("applying", "restore-artifacts-ambiguous"),
        ("reservation", "restore-history-invalid"),
        ("pre-marker", "restore-history-invalid"),
        ("intent", "restore-history-invalid"),
        ("inventory", "restore-artifacts-ambiguous"),
    ] {
        run_lifecycle_journey(&format!("restore-refuse-{case}"), |fixture, capability| {
            let (id, pending, damaged, _) =
                restore_fixture(fixture, capability, case.starts_with("untrusted"))?;
            let conn = fixture.store()?;
            match case {
                "diverged" | "untrusted-diverged" => fs::write(
                    fixture.workspace.join(FORMAT_PATH),
                    format!("{FORMAT_BEFORE} "),
                )?,
                "missing" | "untrusted-missing" => {
                    conn.execute(
                        "DELETE FROM coven_window_replay WHERE proposal_id=?1",
                        [&id],
                    )?;
                }
                "untrusted-mismatch" => {
                    conn.execute(
                        "UPDATE coven_window_replay SET envelope=x'1234' WHERE proposal_id=?1",
                        [&id],
                    )?;
                }
                "duplicate" => {
                    conn.execute("INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,channel,submitted_at,decided_at,detail) SELECT event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,channel,submitted_at,decided_at,detail FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",[&id])?;
                }
                "applying" => fs::write(
                    damaged.with_extension("approve.deciding.invalid"),
                    "applying",
                )?,
                "pre-marker" => {
                    conn.execute("DELETE FROM store_meta WHERE key='threads_window_durability_v1'", [])?;
                }
                "reservation" => {
                    conn.execute("INSERT INTO coven_ward_audit_reservations(token,purpose,reserved_bytes) VALUES (?1,'proposal-approval-automatic',4096)",[format!("proposal:{id}:approve")])?;
                }
                "intent" => {
                    conn.execute("INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,submitted_at,decided_at) SELECT 'validation_verdict',proposal_id,familiar_id,ward_hash,'proposal-apply-intent',files_touched,submitted_at,decided_at FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",[&id])?;
                }
                "inventory" => fs::write(fixture.coven_home.join("pending/unknown"), "ambiguous")?,
                _ => unreachable!(),
            }
            drop(conn);
            fixture.start_daemon()?;
            let before = all_audit_columns(fixture)?;
            let result = request_restore(fixture, &id)?;
            anyhow::ensure!(
                result.status == 409 && result.body["why"] == why,
                "{case}: {result:?}"
            );
            anyhow::ensure!(
                !pending.exists()
                    && fs::read(damaged)? == b"never trust this body"
                    && all_audit_columns(fixture)? == before
            );
            write_evidence(
                fixture,
                "refused",
                &json!({"why":why,"state":state(fixture)?}),
            )?;
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn owner_restore_survives_interruptions_and_concurrent_scheduler() -> Result<()> {
    interruption_cases("restore-interrupt", false)?;
    interruption_cases("restore-untrusted", true)
}

#[test]
fn concurrent_owner_restore_requests_commit_one_receipt() -> Result<()> {
    run_lifecycle_journey("restore-concurrent-owner", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let arrivals = fixture.coven_home.join("test-fixtures/threads-deterministic-clock/restore-lock-arrivals");
        fs::write(&arrivals, b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let path = format!("/api/v1/threads/proposals/{id}/restore");
        let home = fixture.coven_home.clone();
        let first_path = path.clone();
        let first = thread::spawn(move || daemon_http_request(
            &home, "POST", &first_path,
            Some(&json!({"rationale":"Review the verified original"})),
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("first owner request did not reach the publication pause: {error}: {:?}", first.join());
        }
        anyhow::ensure!(fs::metadata(&arrivals)?.len() == 1);
        let home = fixture.coven_home.clone();
        let second = thread::spawn(move || daemon_http_request(
            &home, "POST", &path,
            Some(&json!({"rationale":"Review the verified original"})),
        ));
        let until = Instant::now() + Duration::from_secs(30); // Hang guard, not a latency claim.
        while fs::metadata(&arrivals)?.len() != 2 {
            if second.is_finished() || Instant::now() >= until {
                release_final_commit_pause(fixture, capability)?;
                anyhow::bail!("second owner request did not reach the held lock: {:?}", second.join());
            }
            thread::sleep(Duration::from_millis(10));
        }
        // The paused transaction owns a SQLite lock on Windows. Retain the
        // observable contention now and inspect database state after release.
        write_evidence(fixture, "owner-lock-contention", &json!({"arrivals": 2}))?;
        release_final_commit_pause(fixture, capability)?;
        let first = first.join().unwrap()?;
        let second = second.join().unwrap()?;
        fs::remove_file(arrivals)?;
        anyhow::ensure!(first.0 == 200 && second.0 == 409, "{first:?}, {second:?}");
        anyhow::ensure!(serde_json::from_str::<Value>(&first.1)?["writeApplied"] == json!(false));
        anyhow::ensure!(serde_json::from_str::<Value>(&second.1)?["writeApplied"] == json!(false));
        anyhow::ensure!(fs::read(&pending)? == original && damaged.exists());
        let held = census(fixture, &id, "concurrent", "open_unverified")?;
        anyhow::ensure!(held["restoreRows"].as_array().unwrap().len() == 1 && held["terminalRows"] == json!([]));
        fixture.restart_daemon()?;
        anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
        let after = census(fixture, &id, "concurrent-restart", "open_unverified")?;
        anyhow::ensure!(after["restoreRows"] == held["restoreRows"] && fs::read(&pending)? == original);
        Ok(())
    })
}

#[test]
fn durable_restore_with_lost_response_does_not_republish() -> Result<()> {
    run_lifecycle_journey("restore-lost-success-response", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("restore-after-durable-publication"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let path = format!("/api/v1/threads/proposals/{id}/restore");
        let restore = thread::spawn(move || daemon_http_request(
            &home, "POST", &path,
            Some(&json!({"rationale":"Review the verified original"})),
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("post-publication response pause not reached: {error}: {:?}", restore.join());
        }
        anyhow::ensure!(fs::read(&pending)? == original && damaged.exists());
        // The file is durable but the local publication row is still prepared.
        // Read the committed rows after process termination. A read-only
        // connection cannot open beside this paused write on Windows.
        write_evidence(fixture, "published-no-response", &json!({"pendingMatchesReplay": true, "damagedExists": true}))?;
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        let before: String = fixture.store()?.query_row(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1",
            [&id], |row| row.get(0)
        )?;
        anyhow::ensure!(before == "prepared", "unexpected pre-crash publication: {before}");
        let receipt: i64 = fixture.store()?.query_row(
            "SELECT id FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
            [&id], |row| row.get(0)
        )?;
        for name in ["restore-after-durable-publication", "pause-final-commit", "pause-final-commit.reached"] {
            fs::remove_file(clock.join(name))?;
        }
        fixture.start_daemon()?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(retry.status == 409 && retry.body["writeApplied"] == json!(false), "{retry:?}");
        let after = census(fixture, &id, "lost-response-restart", "open_unverified")?;
        let durable: String = fixture.store()?.query_row(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1",
            [&id], |row| row.get(0)
        )?;
        anyhow::ensure!(after["restoreRows"] == json!([receipt]) && after["terminalRows"] == json!([])
            && durable == "durable"
            && fs::read(&pending)? == original
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        Ok(())
    })
}

fn interruption_cases(kind: &str, untrusted: bool) -> Result<()> {
    for phase in ["before", "after", "race"] {
        run_lifecycle_journey(
            &format!("{kind}-{phase}"),
            |fixture, capability| {
                let (id, pending, damaged, original) = restore_fixture(fixture, capability, untrusted)?;
                fixture.start_daemon()?;
                let clock = fixture
                    .coven_home
                    .join("test-fixtures/threads-deterministic-clock");
                if phase == "before" {
                    fs::write(clock.join("restore-before-commit"), b"")?;
                }
                arm_final_commit_pause(fixture, capability)?;
                let home = fixture.coven_home.clone();
                let path = format!("/api/v1/threads/proposals/{id}/restore");
                let restore = thread::spawn(move || {
                    daemon_http_request(
                        &home,
                        "POST",
                        &path,
                        Some(&json!({"rationale":"Review the verified original"})),
                    )
                });
                if let Err(error) = wait_for_final_commit_pause(fixture) {
                    release_final_commit_pause(fixture, capability)?;
                    anyhow::bail!("{error}: restore returned {:?}", restore.join());
                }
                anyhow::ensure!(!pending.exists());
                if phase == "race" {
                    let home = fixture.coven_home.clone();
                    let body = json!({"capability":capability});
                    let tick = thread::spawn(move || {
                        daemon_http_request(
                            &home,
                            "POST",
                            "/api/v1/internal/threads/test-clock/tick",
                            Some(&body),
                        )
                    });
                    release_final_commit_pause(fixture, capability)?;
                    anyhow::ensure!(restore.join().unwrap()?.0 == 200);
                    anyhow::ensure!(tick.join().unwrap()?.0 == 200);
                } else {
                    fixture.crash_daemon()?;
                    anyhow::ensure!(restore.join().unwrap().is_err());
                    fs::remove_file(clock.join("pause-final-commit"))?;
                    fs::remove_file(clock.join("pause-final-commit.reached"))?;
                    if phase == "before" {
                        fs::remove_file(clock.join("restore-before-commit"))?;
                    }
                    fixture.start_daemon()?;
                    let class = if untrusted {
                        "untrusted_artifacts"
                    } else {
                        "quarantined_opening"
                    };
                    let held = census(fixture, &id, "interrupted", class)?;
                    anyhow::ensure!(
                        held["restoreRows"].as_array().unwrap().len()
                            == usize::from(phase == "after")
                    );
                    anyhow::ensure!(!pending.exists());
                    if phase == "after" {
                        // The retry must repeat the committed rationale, so
                        // the conflict says what it was (#2169).
                        let audit = all_audit_columns(fixture)?;
                        let conflict = fixture.request(
                            "POST",
                            &format!("/api/v1/threads/proposals/{id}/restore"),
                            Some(&json!({"rationale":"Another reason"})),
                        )?;
                        anyhow::ensure!(
                            conflict.status == 409
                                && conflict.body["why"] == "restore-conflict"
                                && conflict.body["writeApplied"] == json!(false)
                                && conflict.body["auditId"] == held["restoreRows"][0]
                                && conflict.body["committedRationale"]
                                    == "Review the verified original",
                            "{conflict:?}"
                        );
                        anyhow::ensure!(
                            !pending.exists() && all_audit_columns(fixture)? == audit
                        );
                    }
                    let resumed = request_restore(fixture, &id)?;
                    anyhow::ensure!(resumed.status == 200, "{resumed:?}");
                }
                anyhow::ensure!(fs::read(&pending)? == original);
                fixture.restart_daemon()?;
                advance_clock_to_offset(fixture, capability, 3600)?;
                tick_scheduler(fixture, capability)?;
                let held = census(fixture, &id, "deadline", "open_unverified")?;
                anyhow::ensure!(
                    held["restoreRows"].as_array().unwrap().len() == 1
                        && held["applyIntentRows"] == json!([])
                        && held["terminalRows"] == json!([])
                );
                fixture.stop_daemon()?;
                let changed = format!("{FORMAT_BEFORE} ");
                fs::write(fixture.workspace.join(FORMAT_PATH), &changed)?;
                fixture.start_daemon()?;
                for label in ["diverged", "restart"] {
                    tick_scheduler(fixture, capability)?;
                    assert_window_terminal(
                        fixture,
                        &id,
                        "proposal_rejected",
                        "evidence_diverged",
                        json!(false),
                    )?;
                    census(fixture, &id, label, "typed_terminal_recorded")?;
                    anyhow::ensure!(
                        fs::read(&damaged)? == b"never trust this body"
                            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == changed
                    );
                    fixture.restart_daemon()?;
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

// #2169: the daemon stops after the restore receipt commits and before the file
// is published, then the target changes. No retry can succeed, so the scheduler
// must end the window itself. Unit tests cover the same sequence for a window
// that kept a quarantined file.
#[test]
fn interrupted_restore_of_an_untrusted_window_closes_once_after_its_target_diverges() -> Result<()> {
    run_lifecycle_journey("restore-untrusted-interrupt-diverged", |fixture, capability| {
        let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let path = format!("/api/v1/threads/proposals/{id}/restore");
        let restore = thread::spawn(move || {
            daemon_http_request(
                &home,
                "POST",
                &path,
                Some(&json!({"rationale":"Review the verified original"})),
            )
        });
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("{error}: restore returned {:?}", restore.join());
        }
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        let clock = fixture
            .coven_home
            .join("test-fixtures/threads-deterministic-clock");
        fs::remove_file(clock.join("pause-final-commit"))?;
        fs::remove_file(clock.join("pause-final-commit.reached"))?;
        let target = fixture.workspace.join(FORMAT_PATH);
        let changed = format!("{FORMAT_BEFORE} ");
        fs::write(&target, &changed)?;
        fixture.start_daemon()?;
        let (publication_state, recorded_stage): (String, String) = fixture.store()?.query_row(
            "SELECT state,stage_name FROM coven_restore_publications WHERE proposal_id=?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let stage_present = fixture.coven_home.join("pending").join(recorded_stage).exists();
        anyhow::ensure!(publication_state == "prepared" && !stage_present,
            "the crash did not leave a stage-free prepared intent: {publication_state}, {stage_present}");
        write_evidence(fixture, "prepared-before-divergence", &json!({
            "publicationState": publication_state,
            "recordedStagePresent": stage_present,
        }))?;

        advance_clock_to_offset(fixture, capability, 3599)?;
        tick_scheduler(fixture, capability)?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(
            retry.status == 409 && retry.body["why"] == "restore-evidence-diverged",
            "{retry:?}"
        );
        let held = census(fixture, &id, "interrupted", "untrusted_artifacts")?;
        anyhow::ensure!(
            held["restoreRows"].as_array().map(Vec::len) == Some(1)
                && held["terminalRows"] == json!([])
                && held["applyIntentRows"] == json!([]),
            "{held}"
        );

        advance_clock_to_offset(fixture, capability, 7200)?;
        for label in ["deadline", "after-restart"] {
            tick_scheduler(fixture, capability)?;
            tick_scheduler(fixture, capability)?;
            assert_window_terminal(
                fixture,
                &id,
                "proposal_rejected",
                "evidence_diverged",
                json!(false),
            )?;
            let publication_state: String = fixture.store()?.query_row(
                "SELECT state FROM coven_restore_publications WHERE proposal_id=?1",
                [&id],
                |row| row.get(0),
            )?;
            anyhow::ensure!(publication_state == "retired",
                "a stage-free prepared intent was not retired before settlement: {publication_state}");
            let closed = census(fixture, &id, label, "typed_terminal_recorded")?;
            anyhow::ensure!(
                closed["restoreRows"] == held["restoreRows"]
                    && closed["terminalRows"].as_array().map(Vec::len) == Some(1)
                    && closed["applyIntentRows"] == json!([]),
                "{closed}"
            );
            anyhow::ensure!(
                !pending.exists()
                    && fs::read(&damaged)? == b"never trust this body"
                    && fs::read_to_string(&target)? == changed
            );
            fixture.restart_daemon()?;
        }
        Ok(())
    })
}

#[test]
fn stage_free_restore_intent_holds_while_its_exact_pending_name_is_a_directory() -> Result<()> {
    run_lifecycle_journey("restore-prepared-exact-name-directory", |fixture, capability| {
        let (id, pending, _, _) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let path = format!("/api/v1/threads/proposals/{id}/restore");
        let restore = thread::spawn(move || {
            daemon_http_request(
                &home,
                "POST",
                &path,
                Some(&json!({"rationale":"Review the verified original"})),
            )
        });
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("{error}: restore returned {:?}", restore.join());
        }
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        let clock = fixture
            .coven_home
            .join("test-fixtures/threads-deterministic-clock");
        fs::remove_file(clock.join("pause-final-commit"))?;
        fs::remove_file(clock.join("pause-final-commit.reached"))?;
        fixture.start_daemon()?;
        fs::create_dir(&pending)?;
        tick_scheduler(fixture, capability)?;
        let publication_state: String = fixture.store()?.query_row(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1",
            [&id],
            |row| row.get(0),
        )?;
        anyhow::ensure!(publication_state == "prepared", "an occupied exact pending name retired its intent: {publication_state}");
        let terminal_count: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN
             ('proposal_approved','proposal_rejected','proposal_vetoed',?2)",
            [id.as_str(), coven_threads_core::AuditEventType::ProposalOutcomeUnresolved.tag()],
            |row| row.get(0),
        )?;
        anyhow::ensure!(terminal_count == 0, "the occupied pending name allowed a terminal");
        write_evidence(fixture, "prepared-exact-name-directory", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn owner_restore_after_deadline_requires_explicit_supersession() -> Result<()> {
    overdue_case("restore-overdue-mixed", false)?;
    overdue_case("restore-overdue-untrusted", true)
}

fn overdue_case(name: &str, untrusted: bool) -> Result<()> {
    run_lifecycle_journey(name, |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, untrusted)?;
        let other = pending.with_extension("json.partial");
        if !untrusted {
            fs::write(&other, b"untrusted")?;
        }
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        tick_scheduler(fixture, capability)?;
        let class = if untrusted {
            "untrusted_artifacts"
        } else {
            "quarantined_opening"
        };
        let held = census(fixture, &id, "held", class)?;
        anyhow::ensure!(held["terminalRows"] == json!([]));
        let result = request_restore(fixture, &id)?;
        anyhow::ensure!(result.status == 200, "{result:?}");
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        anyhow::ensure!(fs::read(&pending)? == original);
        let route = format!("/api/v1/threads/proposals/{id}/reject");
        let veto = proposal_decision_payload(fixture, &id, "Veto after deadline")?;
        let late = fixture.request("POST", &route, Some(&veto))?;
        anyhow::ensure!(
            late.status == 409 && late.body["why"] == "proposal-veto-window-closed",
            "{late:?}"
        );
        let intake = json!({"edits":[{"target":FORMAT_PATH,"contents":FORMAT_AFTER}],"freshIntakeFor":{"proposalId":id,"expectedRevision":veto["expectedRevision"]}});
        let response = fixture.request("POST", "/api/v1/familiars/sage/edits", Some(&intake))?;
        anyhow::ensure!(response.status == 202, "{response:?}");
        let next = response.body["proposalId"]
            .as_str()
            .context("replacement")?;
        tick_scheduler(fixture, capability)?;
        let mut request = proposal_decision_payload(fixture, &id, "Supersede interrupted window")?;
        request["replacementProposalId"] = json!(next);
        request["replacementProposalRevision"] =
            proposal_decision_payload(fixture, next, "")?["expectedRevision"].clone();
        let reply = fixture.request("POST", &route, Some(&request))?;
        anyhow::ensure!(
            reply.status == 200 && reply.body["decision"] == "superseded",
            "{reply:?}"
        );
        let veto = proposal_decision_payload(fixture, next, "Veto fresh proposal")?;
        let reply = fixture.request(
            "POST",
            &format!("/api/v1/threads/proposals/{next}/reject"),
            Some(&veto),
        )?;
        anyhow::ensure!(reply.status == 200, "{reply:?}");
        fixture.restart_daemon()?;
        advance_clock_to_offset(fixture, capability, 10801)?;
        tick_scheduler(fixture, capability)?;
        let w = census_with_count(fixture, &id, "original", "typed_terminal_recorded", 2)?;
        anyhow::ensure!(
            w["closeReason"] == "superseded"
                && w["terminalRows"].as_array().unwrap().len() == 1
                && w["restoreRows"].as_array().unwrap().len() == 1,
            "{w}"
        );
        assert_window_terminal(fixture, next, "proposal_vetoed", "vetoed", Value::Null)?;
        anyhow::ensure!(
            fs::read(damaged)? == b"never trust this body"
                && (untrusted || fs::read(other)? == b"untrusted")
                && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE
        );
        Ok(())
    })
}

#[test]
fn comparison_capacity() -> Result<()> {
    run_lifecycle_journey("probe-capacity", |fixture, capability| {
        let (id, pending, _, _) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let initial = all_audit_columns(fixture)?;
        fixture.store()?.execute("UPDATE coven_ward_audit_capacity SET limit_bytes=used_bytes WHERE singleton=1", [])?;
        let r = request_restore(fixture,&id)?;
        eprintln!("probe capacity {r:?}");
        anyhow::ensure!(r.status >= 400 && !pending.exists() && initial == all_audit_columns(fixture)?);
        anyhow::ensure!(r.status == 507 && r.body["error"]["code"] == "ward_audit_capacity_exceeded",
            "expected typed ledger refusal, observed {r:?}");
        write_evidence(fixture,"capacity",&json!({"status":r.status,"body":r.body,"state":state(fixture)?}))
    })
}

#[test]
fn readable_mismatched_replay_is_retained_for_integrity_review() -> Result<()> {
    for retained_damage in [false, true] {
        run_lifecycle_journey(
            if retained_damage { "mismatch-retained-damage" } else { "mismatch-no-artifact" },
            |fixture, capability| {
                let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
                if !retained_damage {
                    fs::remove_file(&damaged)?;
                }
                let bytes = b"readable but no longer bound".to_vec();
                fixture.store()?.execute(
                    "UPDATE coven_window_replay SET envelope=?1 WHERE proposal_id=?2",
                    rusqlite::params![bytes, id],
                )?;
                fixture.start_daemon()?;
                advance_clock_to_offset(fixture, capability, 7200)?;
                for _ in 0..2 {
                    tick_scheduler(fixture, capability)?;
                    fixture.restart_daemon()?;
                }
                let conn = fixture.store()?;
                let replay: Vec<u8> = conn.query_row(
                    "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1",
                    [&id], |row| row.get(0),
                )?;
                let terminals: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
                    [&id], |row| row.get(0),
                )?;
                anyhow::ensure!(replay == bytes && terminals == 0 && !pending.exists());
                write_evidence(fixture, "integrity-held", &state(fixture)?)?;
                Ok(())
            },
        )?;
    }
    Ok(())
}

#[test]
fn complete_loss_after_valid_restore_receipt_closes_once() -> Result<()> {
    run_lifecycle_journey("restore-total-loss", |fixture, capability| {
        let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let restored = request_restore(fixture, &id)?;
        anyhow::ensure!(restored.status == 200);
        fixture.stop_daemon()?;
        write_evidence(fixture, "before-total-loss", &state(fixture)?)?;
        fs::remove_file(&pending)?;
        fs::remove_file(&damaged)?;
        anyhow::ensure!(fixture.store()?.execute(
            "DELETE FROM coven_window_replay WHERE proposal_id=?1", [&id]
        )? == 1);
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        for _ in 0..2 {
            tick_scheduler(fixture, capability)?;
            assert_window_terminal(fixture, &id, "proposal_rejected", "revalidation_failed", json!(false))?;
            fixture.restart_daemon()?;
        }
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        write_evidence(fixture, "after-total-loss", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn total_loss_after_committed_unpublished_restore_intent_closes_once() -> Result<()> {
    run_lifecycle_journey("restore-prepared-total-loss", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("restore-after-stage-sync"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let route = format!("/api/v1/threads/proposals/{id}/restore");
        let restore = thread::spawn(move || daemon_http_request(
            &home, "POST", &route, Some(&json!({"rationale":"Review the verified original"})),
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("stage sync was not reached: {error}: {:?}", restore.join());
        }
        let stage: PathBuf = fixture.store()?.query_row(
            "SELECT stage_name FROM coven_restore_publications WHERE proposal_id=?1 AND state='prepared'",
            [&id], |row| row.get::<_, String>(0),
        ).map(|name| fixture.coven_home.join("pending").join(name))?;
        anyhow::ensure!(fs::read(&stage)? == original && !pending.exists());
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        for name in ["restore-after-stage-sync", "pause-final-commit", "pause-final-commit.reached"] {
            fs::remove_file(clock.join(name))?;
        }
        // Additional synthetic damage after the process crash; the stage is
        // deliberately absent, so there are no remaining candidate bytes.
        fs::remove_file(&stage)?;
        fs::remove_file(&damaged)?;
        anyhow::ensure!(fixture.store()?.execute(
            "DELETE FROM coven_window_replay WHERE proposal_id=?1", [&id],
        )? == 1);
        write_evidence(fixture, "prepared-total-loss", &state(fixture)?)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        for _ in 0..2 {
            tick_scheduler(fixture, capability)?;
            assert_window_terminal(fixture, &id, "proposal_rejected", "revalidation_failed", json!(false))?;
            fixture.restart_daemon()?;
        }
        let row_state: String = fixture.store()?.query_row(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(row_state == "retired" && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        write_evidence(fixture, "prepared-total-loss-closed", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn owner_restore_capacity_boundary_and_retry() -> Result<()> {
    let mut charge = 0_i64;
    for case in ["measure", "exact", "short"] {
        run_lifecycle_journey(&format!("restore-capacity-{case}"), |fixture, capability| {
            let (id, pending, _, original) = restore_fixture(fixture, capability, true)?;
            let used = |fixture: &ThreadsFixture| -> Result<i64> {
                Ok(fixture.store()?.query_row(
                    "SELECT used_bytes FROM coven_ward_audit_capacity WHERE singleton=1",
                    [], |row| row.get(0),
                )?)
            };
            let before = used(fixture)?;
            if case != "measure" {
                fixture.store()?.execute(
                    "UPDATE coven_ward_audit_capacity SET limit_bytes=used_bytes+?1 WHERE singleton=1",
                    [charge - i64::from(case == "short")],
                )?;
            }
            fixture.start_daemon()?;
            let invalid = fixture.request(
                "POST", &format!("/api/v1/threads/proposals/{id}/restore"),
                Some(&json!({"rationale":" "})),
            )?;
            anyhow::ensure!(invalid.status == 400);
            let response = request_restore(fixture, &id)?;
            let after = used(fixture)?;
            if case == "short" {
                anyhow::ensure!(response.status == 507 && response.body["error"]["details"]["requiredBytes"] == charge && before == after && !pending.exists(), "{response:?}");
                let again = request_restore(fixture, &id)?;
                anyhow::ensure!(again.status == 507);
                fixture.restart_daemon()?;
                anyhow::ensure!(request_restore(fixture, &id)?.status == 507);
                fixture.stop_daemon()?;
                fixture.store()?.execute("UPDATE coven_ward_audit_capacity SET limit_bytes=used_bytes+?1 WHERE singleton=1", [charge])?;
                fixture.start_daemon()?;
                anyhow::ensure!(request_restore(fixture, &id)?.status == 200 && fs::read(&pending)? == original);
            } else {
                anyhow::ensure!(response.status == 200 && fs::read(&pending)? == original, "{response:?}");
                if case == "measure" { charge = after - before; }
                anyhow::ensure!(charge > 0 && after - before == charge);
            }
            write_evidence(fixture, "capacity-final", &state(fixture)?)?;
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn terminal_transaction_rechecks_changed_live_evidence() -> Result<()> {
    run_lifecycle_journey("transaction-live-recheck", |fixture, capability| {
        let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
        let target = fixture.workspace.join(FORMAT_PATH);
        fs::write(&target, format!("{FORMAT_BEFORE} "))?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("recovery-before-terminal-transaction"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let body = json!({"capability":capability});
        let tick = thread::spawn(move || daemon_http_request(
            &home, "POST", "/api/v1/internal/threads/test-clock/tick", Some(&body)
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("second decision was not reached: {error}: {:?}", tick.join());
        }
        fs::write(&target, FORMAT_BEFORE)?;
        release_final_commit_pause(fixture, capability)?;
        anyhow::ensure!(tick.join().unwrap()?.0 == 200);
        fs::remove_file(clock.join("recovery-before-terminal-transaction"))?;
        let terminals: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(terminals == 0 && !pending.exists() && damaged.exists());
        fixture.restart_daemon()?;
        fs::write(&target, format!("{FORMAT_BEFORE} "))?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
        Ok(())
    })
}

#[test]
fn terminal_transaction_rechecks_changed_artifact_inventory() -> Result<()> {
    for case in ["unknown", "claim"] {
        run_lifecycle_journey(&format!("transaction-inventory-{case}"), |fixture, capability| {
            let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
            let target = fixture.workspace.join(FORMAT_PATH);
            let changed = format!("{FORMAT_BEFORE} ");
            fs::write(&target, &changed)?;
            fixture.start_daemon()?;
            advance_clock_to_offset(fixture, capability, 7200)?;
            let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
            fs::write(clock.join("recovery-before-terminal-transaction"), b"")?;
            arm_final_commit_pause(fixture, capability)?;
            let home = fixture.coven_home.clone();
            let body = json!({"capability":capability});
            let tick = thread::spawn(move || daemon_http_request(
                &home, "POST", "/api/v1/internal/threads/test-clock/tick", Some(&body)
            ));
            if let Err(error) = wait_for_final_commit_pause(fixture) {
                release_final_commit_pause(fixture, capability)?;
                anyhow::bail!("second decision was not reached: {error}: {:?}", tick.join());
            }
            let intruder = if case == "unknown" {
                pending.parent().unwrap().join(".unattributed-publication-stage")
            } else {
                pending.with_extension("json.approve.deciding")
            };
            fs::write(&intruder, b"untrusted")?;
            release_final_commit_pause(fixture, capability)?;
            anyhow::ensure!(tick.join().unwrap()?.0 == 200);
            fs::remove_file(clock.join("recovery-before-terminal-transaction"))?;
            let terminals: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
                [&id], |row| row.get(0),
            )?;
            anyhow::ensure!(terminals == 0 && !pending.exists() && damaged.exists() && fs::read_to_string(&target)? == changed);
            fixture.restart_daemon()?;
            tick_scheduler(fixture, capability)?;
            anyhow::ensure!(fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
                [&id], |row| row.get::<_, i64>(0),
            )? == 0);
            if case == "unknown" {
                fs::remove_file(intruder)?;
                tick_scheduler(fixture, capability)?;
                assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
            } else {
                let quarantined = fixture
                    .coven_home
                    .join("pending/quarantine")
                    .read_dir()?
                    .collect::<std::io::Result<Vec<_>>>()?;
                let prefix = format!("{}.invalid.", intruder.file_name().unwrap().to_string_lossy());
                anyhow::ensure!(quarantined
                    .iter()
                    .any(|entry| entry.file_name().to_string_lossy().starts_with(&prefix)));
            }
            write_evidence(fixture, "inventory-final", &state(fixture)?)?;
            Ok(())
        })?;
    }
    Ok(())
}

// Exercise mutations after the first damaged-window decision and before the
// second decision inside the terminal transaction. Direct SQL writes here are
// synthetic fixture damage, not a second audit writer or a supported owner API.
fn transaction_database_recheck(case: &str) -> Result<()> {
    run_lifecycle_journey(&format!("transaction-db-recheck-{case}"), |fixture, capability| {
        let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
        let target = fixture.workspace.join(FORMAT_PATH);
        let first_target = format!("{FORMAT_BEFORE} ");
        fs::write(&target, &first_target)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("recovery-before-terminal-transaction"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let body = json!({"capability":capability});
        let tick = thread::spawn(move || daemon_http_request(
            &home, "POST", "/api/v1/internal/threads/test-clock/tick", Some(&body)
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("second decision was not reached: {error}: {:?}", tick.join());
        }
        let (submission_id, original_replay, visibility): (i64, Vec<u8>, i64) = fixture.store()?.query_row(
            "SELECT submission_id,envelope,visibility_interrupted FROM coven_window_replay WHERE proposal_id=?1",
            [&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        )?;
        match case {
            "replay-removed" => { fixture.store()?.execute(
                "DELETE FROM coven_window_replay WHERE proposal_id=?1", [&id]
            )?; }
            "replay-replaced" => { fixture.store()?.execute(
                "UPDATE coven_window_replay SET envelope=x'1234' WHERE proposal_id=?1", [&id]
            )?; }
            "reservation" => { fixture.store()?.execute(
                "INSERT INTO coven_ward_audit_reservations(token,purpose,reserved_bytes) VALUES (?1,'proposal-approval-automatic',4096)",
                [format!("proposal:{id}:approve")]
            )?; }
            "malformed-receipt" => { fixture.store()?.execute(
                "INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,approver,detail,files_touched,channel,submitted_at,decided_at) SELECT 'validation_verdict',proposal_id,familiar_id,ward_hash,'proposal-restore','owner:local-ipc','{}',files_touched,channel,submitted_at,decided_at FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
                [&id]
            )?; }
            "preexisting-terminal-row" => { fixture.store()?.execute(
                "INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,detail,files_touched,channel,submitted_at,decided_at) SELECT 'proposal_rejected',proposal_id,familiar_id,ward_hash,'evidence_diverged',?2,files_touched,channel,submitted_at,decided_at FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
                rusqlite::params![id,json!({"reason":"evidence_diverged","replay_hash_matched":false,"rationale":null}).to_string()]
            )?; }
            "contradictory-opening" => { fixture.store()?.execute(
                "INSERT INTO ward_audit (event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,channel,submitted_at,decided_at,detail) SELECT event_type,proposal_id,familiar_id,ward_hash,decision,files_touched,channel,submitted_at,decided_at,detail FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_window_opened'",
                [&id]
            )?; }
            "same-close-reason" => { fs::write(&target, format!("{FORMAT_BEFORE}  "))?; }
            _ => unreachable!(),
        }
        write_evidence(fixture, "between-decisions", &state(fixture)?)?;
        release_final_commit_pause(fixture, capability)?;
        anyhow::ensure!(tick.join().unwrap()?.0 == 200);
        fs::remove_file(clock.join("recovery-before-terminal-transaction"))?;
        let terminal_count = |fixture: &ThreadsFixture| -> Result<i64> {
            Ok(fixture.store()?.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
                [&id], |row| row.get(0)
            )?)
        };
        let expected = i64::from(matches!(case, "preexisting-terminal-row" | "same-close-reason"));
        anyhow::ensure!(terminal_count(fixture)? == expected && !pending.exists() && damaged.exists());
        if matches!(case, "replay-removed" | "replay-replaced") {
            write_evidence(fixture, "held-before-repair", &state(fixture)?)?;
        }
        if case == "replay-removed" {
            let remaining: i64 = fixture.store()?.query_row(
                "SELECT COUNT(*) FROM coven_window_replay WHERE proposal_id=?1", [&id], |row| row.get(0)
            )?;
            anyhow::ensure!(remaining == 0);
        }
        if case == "replay-replaced" {
            let observed: Vec<u8> = fixture.store()?.query_row(
                "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1", [&id], |row| row.get(0)
            )?;
            anyhow::ensure!(observed == [0x12, 0x34]);
        }
        if case == "replay-removed" {
            fixture.store()?.execute(
                "INSERT INTO coven_window_replay (proposal_id,submission_id,envelope,visibility_interrupted) VALUES (?1,?2,?3,?4)",
                rusqlite::params![id,submission_id,original_replay,visibility]
            )?;
        } else if case == "replay-replaced" {
            fixture.store()?.execute(
                "UPDATE coven_window_replay SET envelope=?2 WHERE proposal_id=?1",
                rusqlite::params![id,original_replay]
            )?;
        }
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        let after = terminal_count(fixture)?;
        let after_expected = if matches!(case, "replay-removed" | "replay-replaced") { 1 } else { expected };
        anyhow::ensure!(after == after_expected, "{case}: expected {after_expected} terminals, saw {after}");
        let final_target = fs::read_to_string(&target)?;
        if case == "same-close-reason" {
            anyhow::ensure!(final_target == format!("{FORMAT_BEFORE}  "));
            assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
        } else {
            anyhow::ensure!(final_target == first_target);
        }
        write_evidence(fixture, "after-restart", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn terminal_transaction_rechecks_removed_replay() -> Result<()> { transaction_database_recheck("replay-removed") }
#[test]
fn terminal_transaction_rechecks_replaced_replay() -> Result<()> { transaction_database_recheck("replay-replaced") }
#[test]
fn terminal_transaction_rechecks_new_reservation() -> Result<()> { transaction_database_recheck("reservation") }
#[test]
fn terminal_transaction_rechecks_malformed_receipt() -> Result<()> { transaction_database_recheck("malformed-receipt") }
#[test]
fn terminal_transaction_rechecks_preexisting_terminal_row() -> Result<()> { transaction_database_recheck("preexisting-terminal-row") }
#[test]
fn terminal_transaction_rechecks_contradictory_opening() -> Result<()> { transaction_database_recheck("contradictory-opening") }
#[test]
fn terminal_transaction_rechecks_same_reason_with_new_target() -> Result<()> { transaction_database_recheck("same-close-reason") }

#[test]
fn terminal_audit_capacity_holds_replay_until_expansion() -> Result<()> {
    run_lifecycle_journey("terminal-capacity-hold-retry", |fixture, capability| {
        let (id, pending, damaged, _) = restore_fixture(fixture, capability, true)?;
        let target = fixture.workspace.join(FORMAT_PATH);
        let changed = format!("{FORMAT_BEFORE} ");
        fs::write(&target, &changed)?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        fixture.store()?.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes=used_bytes WHERE singleton=1",
            [],
        )?;
        for label in ["full", "restart-full"] {
            tick_scheduler(fixture, capability)?;
            let (terminals, copies): (i64, i64) = fixture.store()?.query_row(
                "SELECT (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')),
                        (SELECT COUNT(*) FROM coven_window_replay WHERE proposal_id=?1)",
                [&id], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            anyhow::ensure!(terminals == 0 && copies == 1 && !pending.exists() && damaged.exists() && fs::read_to_string(&target)? == changed, "{label}: {terminals} terminals, {copies} replay copies");
            fixture.restart_daemon()?;
        }
        fixture.stop_daemon()?;
        fixture.store()?.execute(
            "UPDATE coven_ward_audit_capacity SET limit_bytes=used_bytes+?1 WHERE singleton=1",
            [1_000_000_i64],
        )?;
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
        anyhow::ensure!(fs::read_to_string(&target)? == changed && damaged.exists());
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &id, "proposal_rejected", "evidence_diverged", json!(false))?;
        Ok(())
    })
}

#[test]
fn attributed_restore_stage_allows_unrelated_damage_healthy_and_veto_paths() -> Result<()> {
    run_lifecycle_journey("restore-stage-unrelated-liveness", |fixture, capability| {
        let retain_intake = |fixture: &ThreadsFixture, label: &str| -> Result<()> {
            fs::copy(
                fixture.artifact_dir.join("audit-lifecycle-intake.json"),
                fixture.artifact_dir.join(format!("audit-lifecycle-intake-{label}.json")),
            )?;
            Ok(())
        };
        let (a, a_pending, a_damaged, original) = restore_fixture(fixture, capability, true)?;
        retain_intake(fixture, "a")?;
        fixture.start_daemon()?;
        let (b, b_pending, b_damaged, _) = restore_fixture(fixture, capability, true)?;
        retain_intake(fixture, "b")?;
        fixture.start_daemon()?;
        let (c, _) = open(fixture, capability)?;
        retain_intake(fixture, "c")?;
        let (d, _) = open(fixture, capability)?;
        retain_intake(fixture, "d")?;
        fixture.stop_daemon()?;
        fixture.store()?.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1", [&b])?;
        fixture.start_daemon()?;
        advance_clock_to_offset(fixture, capability, 120)?;
        let directory = a_pending.parent().context("pending directory")?;
        let before = fs::read_dir(directory)?
            .map(|entry| Ok(entry?.file_name()))
            .collect::<std::io::Result<std::collections::BTreeSet<_>>>()?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("restore-after-stage-sync"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let route = format!("/api/v1/threads/proposals/{a}/restore");
        let restore = thread::spawn(move || daemon_http_request(
            &home, "POST", &route, Some(&json!({"rationale":"Review the verified original"}))
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("staged publication pause was not reached: {error}: {:?}", restore.join());
        }
        let stages = fs::read_dir(directory)?
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|entry| !before.contains(&entry.file_name()))
            .collect::<Vec<_>>();
        anyhow::ensure!(stages.len() == 1, "expected one interrupted stage, saw {stages:?}");
        let stage = stages[0].path();
        anyhow::ensure!(fs::read(&stage)? == original && !a_pending.exists() && !b_pending.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            anyhow::ensure!(fs::metadata(&stage)?.permissions().mode() & 0o077 == 0,
                "recorded stage is readable outside its owner");
        }
        // The paused transaction holds a SQLite lock on Windows. Snapshot
        // database state after the crash; these filesystem facts were just
        // independently asserted while the daemon was paused.
        write_evidence(fixture, "publication-stage-paused", &json!({"stageCount": 1, "stageMatchesReplay": true, "pendingPublished": false}))?;
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        let (publication_state, recorded_stage): (String, String) = fixture.store()?.query_row(
            "SELECT state,stage_name FROM coven_restore_publications WHERE proposal_id=?1",
            [&a], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(publication_state == "prepared"
            && stage.file_name().and_then(|name| name.to_str()) == Some(recorded_stage.as_str()),
            "the interrupted stage lost its committed attribution");
        write_evidence(fixture, "publication-stage-postcrash", &state(fixture)?)?;
        for name in ["restore-after-stage-sync", "pause-final-commit", "pause-final-commit.reached"] {
            fs::remove_file(clock.join(name))?;
        }
        fixture.start_daemon()?;
        anyhow::ensure!(stage.exists() && !a_pending.exists());
        let a_replay: Vec<u8> = fixture.store()?.query_row(
            "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1",
            [&a], |row| row.get(0),
        )?;
        anyhow::ensure!(a_replay == original, "A lost its bound replay in the process crash");
        fs::write(&stage, b"not a prefix of the committed replay")?;
        let refused = request_restore(fixture, &a)?;
        let rows: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1",
            [&a], |row| row.get(0),
        )?;
        anyhow::ensure!(refused.status == 409 && rows == 1 && stage.exists(),
            "tampered stage created another publication intent: {refused:?}, {rows}");
        fs::write(&stage, &original)?;
        // Synthetic subsequent damage: stage ownership must still be scoped
        // when the database replay copy is gone.
        fixture.store()?.execute("DELETE FROM coven_window_replay WHERE proposal_id=?1", [&a])?;
        write_evidence(fixture, "publication-stage-restarted", &state(fixture)?)?;
        let veto = proposal_decision_payload(fixture, &d, "Veto an independent proposal")?;
        let response = fixture.request("POST", &format!("/api/v1/threads/proposals/{d}/reject"), Some(&veto))?;
        anyhow::ensure!(response.status == 200, "{response:?}");
        assert_window_terminal(fixture, &d, "proposal_vetoed", "vetoed", Value::Null)?;
        advance_clock_to_offset(fixture, capability, 7200)?;
        tick_scheduler(fixture, capability)?;
        assert_window_terminal(fixture, &c, "proposal_approved", "applied", json!(true))?;
        let a_terminals: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
            [&a], |row| row.get(0),
        )?;
        anyhow::ensure!(a_terminals == 0 && stage.exists() && a_damaged.exists() && b_damaged.exists());
        assert_window_terminal(fixture, &b, "proposal_rejected", "revalidation_failed", json!(false))?;
        write_evidence(fixture, "publication-stage-independent-b", &state(fixture)?)?;
        fixture.restart_daemon()?;
        tick_scheduler(fixture, capability)?;
        anyhow::ensure!(stage.exists());
        let a_terminals: i64 = fixture.store()?.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed')",
            [&a], |row| row.get(0),
        )?;
        anyhow::ensure!(a_terminals == 0, "the interrupted publication settled without resolving its stage");
        assert_window_terminal(fixture, &b, "proposal_rejected", "revalidation_failed", json!(false))?;
        assert_window_terminal(fixture, &c, "proposal_approved", "applied", json!(true))?;
        assert_window_terminal(fixture, &d, "proposal_vetoed", "vetoed", Value::Null)?;
        anyhow::ensure!(fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_AFTER);
        write_evidence(fixture, "publication-stage-final", &state(fixture)?)?;
        fs::write(&stage, b"not a prefix of the committed replay")?;
        let census = fixture.daemon_command(&["ward", "audit-census", "--json"])?;
        anyhow::ensure!(census.status.success(), "tampered-stage census failed: {census:?}");
        let report: Value = serde_json::from_slice(&census.stdout)?;
        anyhow::ensure!(report["unattributedArtifactEntries"] == 0,
            "a bound stage lost its durable ownership: {report}");
        write_evidence(fixture, "publication-stage-tampered", &report)?;
        fixture.store()?.execute(
            "UPDATE coven_restore_publications SET pending_name=?2 WHERE proposal_id=?1",
            rusqlite::params![a, format!("../outside-{a}.json")],
        )?;
        let malformed = fixture.daemon_command(&["ward", "audit-census", "--json"])?;
        anyhow::ensure!(malformed.status.success());
        let report: Value = serde_json::from_slice(&malformed.stdout)?;
        anyhow::ensure!(report["unattributedArtifactEntries"] == 1,
            "a malformed stage binding was accepted: {report}");
        write_evidence(fixture, "publication-stage-malformed-row", &report)?;
        Ok(())
    })
}

#[test]
fn owner_retry_after_stage_sync_uses_a_new_publication_identity() -> Result<()> {
    run_lifecycle_journey("restore-stage-owner-retry", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("restore-after-stage-sync"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        let home = fixture.coven_home.clone();
        let route = format!("/api/v1/threads/proposals/{id}/restore");
        let restore = thread::spawn(move || daemon_http_request(
            &home, "POST", &route, Some(&json!({"rationale":"Review the verified original"})),
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("stage sync was not reached: {error}: {:?}", restore.join());
        }
        let stage: PathBuf = fixture.store()?.query_row(
            "SELECT stage_name FROM coven_restore_publications WHERE proposal_id=?1 AND state='prepared'",
            [&id], |row| row.get::<_, String>(0),
        ).map(|name| fixture.coven_home.join("pending").join(name))?;
        anyhow::ensure!(stage.exists() && !pending.exists() && damaged.exists());
        fixture.crash_daemon()?;
        anyhow::ensure!(restore.join().unwrap().is_err());
        for name in ["restore-after-stage-sync", "pause-final-commit", "pause-final-commit.reached"] {
            fs::remove_file(clock.join(name))?;
        }
        fixture.start_daemon()?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(retry.status == 200 && retry.body["writeApplied"] == json!(false), "{retry:?}");
        anyhow::ensure!(!stage.exists() && fs::read(&pending)? == original && damaged.exists());
        let conn = fixture.store()?;
        let states = conn.prepare(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1 ORDER BY publication_id",
        )?.query_map([&id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let receipts: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(states == vec!["retired".to_string(), "durable".to_string()] && receipts == 1,
            "unexpected retry history: {states:?}, receipts={receipts}");
        drop(conn);
        fixture.restart_daemon()?;
        anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
        write_evidence(fixture, "stage-owner-retry", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn owner_retry_reclaims_proven_own_stages_before_global_stage_admission() -> Result<()> {
    run_lifecycle_journey("restore-own-stage-capacity-retry", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        fixture.start_daemon()?;
        let first = request_restore(fixture, &id)?;
        anyhow::ensure!(first.status == 200 && fs::read(&pending)? == original, "{first:?}");
        fixture.stop_daemon()?;
        fs::remove_file(&pending)?;
        let conn = fixture.store()?;
        let (submission, receipt, detail): (i64, i64, String) = conn.query_row(
            "SELECT s.id,r.id,s.detail FROM ward_audit s JOIN ward_audit r
             ON r.proposal_id=s.proposal_id WHERE s.proposal_id=?1
             AND s.event_type='proposal_submitted' AND r.event_type='validation_verdict'
             AND r.decision='proposal-restore'",
            [&id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let digest = serde_json::from_str::<Value>(&detail)?["windowReplayV1"]
            .as_str().context("submission replay digest")?.to_owned();
        let pending_name = pending.file_name().and_then(|name| name.to_str())
            .context("pending basename")?;
        let mut stages = Vec::new();
        for _ in 0..64 {
            let stage_name = format!(".restore-{}.staged", Uuid::new_v4());
            fs::write(fixture.coven_home.join("pending").join(&stage_name), &original)?;
            conn.execute(
                "INSERT INTO coven_restore_publications
                 (proposal_id,submission_id,restore_receipt_id,stage_name,pending_name,replay_sha256,state)
                 VALUES (?1,?2,?3,?4,?5,?6,'retired')",
                rusqlite::params![id, submission, receipt, stage_name, pending_name, digest],
            )?;
            stages.push(stage_name);
        }
        anyhow::ensure!(conn.execute(
            "UPDATE coven_restore_publication_capacity SET per_window_limit=66 WHERE singleton=1",
            [],
        )? == 1);
        drop(conn);
        fixture.start_daemon()?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(retry.status == 200 && retry.body["writeApplied"] == json!(false),
            "proven own stages blocked retry: {retry:?}");
        let conn = fixture.store()?;
        let (rows, receipts): (i64, i64) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1),
                    (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1
                     AND event_type='validation_verdict' AND decision='proposal-restore')",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(rows == 66 && receipts == 1 && fs::read(&pending)? == original
            && damaged.exists() && stages.iter().all(|name| !fixture.coven_home.join("pending").join(name).exists())
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE,
            "unexpected own-stage retry: {rows} rows, {receipts} receipts");
        drop(conn);
        fixture.restart_daemon()?;
        anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
        write_evidence(fixture, "own-stage-capacity-retry", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn operator_expands_global_stage_capacity_without_deleting_foreign_stages() -> Result<()> {
    run_lifecycle_journey("restore-global-stage-capacity-expansion", |fixture, capability| {
        let (foreign_id, foreign_pending) = open(fixture, capability)?;
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        let conn = fixture.store()?;
        let (submission, detail): (i64, String) = conn.query_row(
            "SELECT id,detail FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_submitted'",
            [&foreign_id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let digest = serde_json::from_str::<Value>(&detail)?["windowReplayV1"]
            .as_str().context("foreign submission replay digest")?.to_owned();
        let pending_name = foreign_pending.file_name().and_then(|name| name.to_str())
            .context("foreign pending basename")?;
        let mut foreign_stages = Vec::new();
        for _ in 0..64 {
            let stage_name = format!(".restore-{}.staged", Uuid::new_v4());
            fs::write(fixture.coven_home.join("pending").join(&stage_name), b"")?;
            conn.execute(
                "INSERT INTO coven_restore_publications
                 (proposal_id,submission_id,stage_name,pending_name,replay_sha256,state)
                 VALUES (?1,?2,?3,?4,?5,'retired')",
                rusqlite::params![foreign_id, submission, stage_name, pending_name, digest],
            )?;
            foreign_stages.push(stage_name);
        }
        drop(conn);
        fixture.start_daemon()?;
        let held = request_restore(fixture, &id)?;
        anyhow::ensure!(held.status == 503 && held.body["why"] == "restore-publication-capacity-exceeded"
            && held.body["writeApplied"] == json!(false), "{held:?}");
        let conn = fixture.store()?;
        let counts: (i64, i64) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1),
                    (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1
                     AND event_type='validation_verdict' AND decision='proposal-restore')",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(counts == (0, 0) && !pending.exists() && damaged.exists()
            && foreign_stages.iter().all(|name| fixture.coven_home.join("pending").join(name).exists())
            && conn.query_row("SELECT envelope FROM coven_window_replay WHERE proposal_id=?1",
                [&id], |row| row.get::<_, Vec<u8>>(0))? == original,
            "global stage hold changed authority evidence: {counts:?}");
        drop(conn);
        write_evidence(fixture, "global-stage-capacity-held", &state(fixture)?)?;
        fixture.stop_daemon()?;
        let updated = fixture.store()?.execute(
            "UPDATE coven_restore_stage_capacity SET count_limit=65
             WHERE singleton=1 AND count_limit=64",
            [],
        )?;
        anyhow::ensure!(updated == 1, "operator stage expansion was not persisted");
        fixture.start_daemon()?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(retry.status == 200 && retry.body["writeApplied"] == json!(false), "{retry:?}");
        let conn = fixture.store()?;
        let counts: (i64, i64) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1),
                    (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1
                     AND event_type='validation_verdict' AND decision='proposal-restore')",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(counts == (1, 1) && fs::read(&pending)? == original
            && foreign_stages.iter().all(|name| fixture.coven_home.join("pending").join(name).exists())
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE,
            "stage expansion changed foreign evidence or target: {counts:?}");
        drop(conn);
        fixture.restart_daemon()?;
        anyhow::ensure!(request_restore(fixture, &id)?.status == 409);
        write_evidence(fixture, "global-stage-capacity-expanded", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn owner_publication_row_limit_rolls_back_a_new_restore_receipt() -> Result<()> {
    run_lifecycle_journey("restore-publication-row-limit", |fixture, capability| {
        let (id, pending, damaged, original) = restore_fixture(fixture, capability, true)?;
        let conn = fixture.store()?;
        let (submission, detail): (i64, String) = conn.query_row(
            "SELECT id,detail FROM ward_audit WHERE proposal_id=?1 AND event_type='proposal_submitted'",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let digest = serde_json::from_str::<Value>(&detail)?["windowReplayV1"]
            .as_str().context("submission replay digest")?.to_string();
        let pending_name = pending.file_name().and_then(|name| name.to_str())
            .context("pending basename")?;
        for _ in 0..64 {
            conn.execute(
                "INSERT INTO coven_restore_publications
                 (proposal_id,submission_id,stage_name,pending_name,replay_sha256,state)
                 VALUES (?1,?2,?3,?4,?5,'retired')",
                rusqlite::params![id,submission,format!(".restore-{}.staged", Uuid::new_v4()),pending_name,digest],
            )?;
        }
        drop(conn);
        fixture.start_daemon()?;
        let response = request_restore(fixture, &id)?;
        anyhow::ensure!(response.status == 503 && response.body["why"] == "restore-publication-capacity-exceeded"
            && response.body["writeApplied"] == json!(false), "{response:?}");
        let conn = fixture.store()?;
        let receipts: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
            [&id], |row| row.get(0),
        )?;
        let rows: i64 = conn.query_row(
            "SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(receipts == 0 && rows == 64 && !pending.exists() && damaged.exists()
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        let replay: Vec<u8> = conn.query_row(
            "SELECT envelope FROM coven_window_replay WHERE proposal_id=?1",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(replay == original);
        write_evidence(fixture, "publication-row-limit", &state(fixture)?)?;
        drop(conn);
        fixture.stop_daemon()?;
        let expanded = fixture.store()?.execute(
            "UPDATE coven_restore_publication_capacity
             SET per_window_limit=65 WHERE singleton=1 AND per_window_limit=64",
            [],
        )?;
        anyhow::ensure!(expanded == 1, "operator expansion did not change the local limit");
        fixture.start_daemon()?;
        let retry = request_restore(fixture, &id)?;
        anyhow::ensure!(retry.status == 200 && fs::read(&pending)? == original,
            "restoration did not recover after capacity expansion: {retry:?}");
        let conn = fixture.store()?;
        let counts: (i64, i64) = conn.query_row(
            "SELECT (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1),
                    (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1
                     AND event_type='validation_verdict' AND decision='proposal-restore')",
            [&id], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(counts == (65, 1) && damaged.exists()
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE,
            "capacity retry changed authority evidence: {counts:?}");
        write_evidence(fixture, "publication-row-expanded", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn automatic_restore_retries_a_crashed_preowner_stage_with_a_new_identity() -> Result<()> {
    run_lifecycle_journey("restore-automatic-stage-retry", |fixture, capability| {
        let (id, pending) = open(fixture, capability)?;
        let original = fs::read(&pending)?;
        let clock = fixture.coven_home.join("test-fixtures/threads-deterministic-clock");
        fs::write(clock.join("restore-after-stage-sync"), b"")?;
        arm_final_commit_pause(fixture, capability)?;
        fs::remove_file(&pending)?;
        let home = fixture.coven_home.clone();
        let listing = thread::spawn(move || daemon_http_request(
            &home, "GET", "/api/v1/threads/proposals", None,
        ));
        if let Err(error) = wait_for_final_commit_pause(fixture) {
            release_final_commit_pause(fixture, capability)?;
            anyhow::bail!("automatic stage sync was not reached: {error}: {:?}", listing.join());
        }
        let stage: PathBuf = fixture.store()?.query_row(
            "SELECT stage_name FROM coven_restore_publications
             WHERE proposal_id=?1 AND restore_receipt_id IS NULL AND state='prepared'",
            [&id], |row| row.get::<_, String>(0),
        ).map(|name| fixture.coven_home.join("pending").join(name))?;
        anyhow::ensure!(fs::read(&stage)? == original && !pending.exists());
        fixture.crash_daemon()?;
        anyhow::ensure!(listing.join().unwrap().is_err());
        for name in ["restore-after-stage-sync", "pause-final-commit", "pause-final-commit.reached"] {
            fs::remove_file(clock.join(name))?;
        }
        fixture.start_daemon()?;
        tick_scheduler(fixture, capability)?;
        let listing = fixture.request("GET", "/api/v1/threads/proposals", None)?;
        write_evidence(fixture, "automatic-stage-restarted", &state(fixture)?)?;
        let observed = fs::read(&pending);
        let preowner_rows = fixture.store()?.prepare(
            "SELECT state FROM coven_restore_publications WHERE proposal_id=?1 ORDER BY publication_id",
        )?.query_map([&id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        anyhow::ensure!(listing.status == 200 && observed.as_ref().is_ok_and(|bytes| bytes == &original)
            && !stage.exists(),
            "automatic retry did not republish: listing={listing:?}, pending={observed:?}, stage={}, rows={preowner_rows:?}", stage.exists());
        let conn = fixture.store()?;
        let rows = conn.prepare(
            "SELECT restore_receipt_id,state FROM coven_restore_publications
             WHERE proposal_id=?1 ORDER BY publication_id",
        )?.query_map([&id], |row| Ok((row.get::<_, Option<i64>>(0)?,row.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let receipts: i64 = conn.query_row(
            "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
            [&id], |row| row.get(0),
        )?;
        anyhow::ensure!(rows == vec![(None,"retired".to_string()),(None,"durable".to_string())]
            && receipts == 0, "automatic retry history: {rows:?}, receipts={receipts}");
        drop(conn);
        fixture.restart_daemon()?;
        anyhow::ensure!(fs::read(&pending)? == original
            && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE);
        write_evidence(fixture, "automatic-stage-retry", &state(fixture)?)?;
        Ok(())
    })
}

#[test]
fn committed_restore_intent_survives_a_failed_store_directory_barrier() -> Result<()> {
    let capability = Uuid::new_v4().to_string();
    run_fixture_journey(
        "restore-postcommit-store-barrier",
        |evidence| {
            ThreadsFixture::start_with_setup_and_start(
                evidence,
                |home, workspace| {
                    seed_clock(home, &capability)?;
                    seed_output_auto(home, workspace, true)?;
                    let root = home.join("test-fixtures");
                    let power = root.join("ward-power-loss");
                    fs::create_dir_all(&power)?;
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
                        fs::set_permissions(&power, fs::Permissions::from_mode(0o700))?;
                    }
                    write_private_fixture_file(&power.join("enabled"), "ward_power_loss_v1\n")?;
                    write_private_fixture_file(&power.join("capability"), &capability)
                },
                |fixture| fixture.start_owned_daemon_with_readiness(|child, home| child.wait_for_health(home)),
            )
        },
        |fixture| {
            let (id, pending, damaged, original) = restore_fixture(fixture, &capability, true)?;
            fixture.start_daemon()?;
            super::super::ward_power_loss_cases::power_loss_baseline(fixture, &capability)?;
            let conn = fixture.store()?;
            conn.execute_batch("PRAGMA synchronous=NORMAL")?;
            conn.execute("INSERT INTO store_meta(key,value) VALUES (?1,'unsynced')",
                [format!("restore-barrier-prime-{}", Uuid::new_v4())])?;
            drop(conn);
            let armed = fixture.request(
                "POST", "/api/v1/internal/ward/power-loss",
                Some(&json!({"capability":capability,"action":"fail-next-store-directory-barrier"})),
            )?;
            anyhow::ensure!(armed.status == 200, "store barrier fixture: {armed:?}");
            let first = request_restore(fixture, &id)?;
            anyhow::ensure!(first.status != 200 && first.body["restored"] != true, "false restore acknowledgment: {first:?}");
            let conn = fixture.store()?;
            let (receipt_count, prepared_count): (i64,i64) = conn.query_row(
                "SELECT
                  (SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'),
                  (SELECT COUNT(*) FROM coven_restore_publications WHERE proposal_id=?1 AND state='prepared')",
                [&id], |row| Ok((row.get(0)?,row.get(1)?)),
            )?;
            anyhow::ensure!(receipt_count == 1 && prepared_count == 1 && !pending.exists()
                && damaged.exists(), "post-COMMIT barrier lost its intent: {receipt_count}, {prepared_count}");
            drop(conn);
            write_evidence(fixture, "postcommit-barrier", &state(fixture)?)?;
            fixture.restart_daemon()?;
            let retry = request_restore(fixture, &id)?;
            anyhow::ensure!(retry.status == 200 && retry.body["writeApplied"] == json!(false)
                && fs::read(&pending)? == original, "post-COMMIT retry: {retry:?}");
            let conn = fixture.store()?;
            let rows = conn.prepare(
                "SELECT state FROM coven_restore_publications WHERE proposal_id=?1 ORDER BY publication_id",
            )?.query_map([&id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let receipts: i64 = conn.query_row(
                "SELECT COUNT(*) FROM ward_audit WHERE proposal_id=?1 AND event_type='validation_verdict' AND decision='proposal-restore'",
                [&id], |row| row.get(0),
            )?;
            anyhow::ensure!(rows == vec!["retired".to_string(),"durable".to_string()]
                && receipts == 1 && fs::read_to_string(fixture.workspace.join(FORMAT_PATH))? == FORMAT_BEFORE,
                "post-COMMIT retry history: {rows:?}, receipts={receipts}");
            write_evidence(fixture, "postcommit-barrier-retry", &state(fixture)?)?;
            Ok(())
        },
    )
}
