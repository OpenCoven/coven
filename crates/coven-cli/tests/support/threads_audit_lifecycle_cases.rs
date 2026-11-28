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
    Ok(json!({
        "audit_rows": ward_audit_jsonl(&database)?,
        "audit_all_columns": all_audit_columns(fixture)?,
        "schema": sqlite_schema(&database)?,
        "pending": inventory(&fixture.coven_home.join("pending"))?,
        "workspace": inventory(&fixture.workspace)?,
        "target_bytes": fs::read(fixture.workspace.join(FORMAT_PATH))?,
    }))
}

fn census(fixture: &ThreadsFixture, id: &str, label: &str, expected: &str) -> Result<Value> {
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
    anyhow::ensure!(report["complete"] == true && windows.len() == 1);
    anyhow::ensure!(
        window["classification"] == expected,
        "unexpected classification at {label}: {report}"
    );
    Ok(window.clone())
}

fn open(fixture: &mut ThreadsFixture, capability: &str) -> Result<(String, PathBuf)> {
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
    tick_scheduler(fixture, capability)?;
    let (submitted, opened, terminals): (i64, i64, i64) = fixture.store()?.query_row(
        "SELECT SUM(event_type='proposal_submitted'), SUM(event_type='proposal_window_opened'),
                SUM(event_type IN ('proposal_approved','proposal_rejected','proposal_vetoed'))
         FROM ward_audit WHERE proposal_id=?1",
        [&id],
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
        let (id, pending) = open(fixture, capability)?;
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
            Corruption::Orphan => fs::remove_file(&pending)?,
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
    for missing_ward in [false, true] {
        run_lifecycle_journey(
            &format!("audit-lifecycle-real-claim-missing-ward-{missing_ward}"),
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
                let expected = if missing_ward {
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
