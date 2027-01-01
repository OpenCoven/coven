//! Real-daemon restart integration tests proving daemon-owned `coven-agents`
//! conversation persistence, optimistic revision & binding safety, reused
//! tool-call ID rejection, durable invocation replay/refusal/`RecoveryRequired`
//! separation, corrupt-storage fail-closed behavior, and cancellation before
//! settlement across daemon restarts (`OpenCoven/coven#2312`).
//!
//! Scope note: these tests use deterministic fixtures against isolated scratch
//! `COVEN_HOME` directories only. They do not prove live providers, distributed
//! fencing, public API guarantees, or UI acceptance.

use std::fs;
use std::path::Path;

use anyhow::Result;
use serde_json::{json, Value};
use uuid::Uuid;

// Reuses the shared cross-platform Unix/Windows real-daemon fixture; not every
// helper in `threads_daemon.rs` is needed by this suite.
#[allow(dead_code)]
#[path = "fixtures/threads_daemon.rs"]
mod threads_daemon;
use threads_daemon::{run_journey, HttpResponse, ThreadsFixture};

const TURNS_ROUTE: &str = "/api/v1/internal/native-agent/turns";
const INSPECT_CONVERSATION_ROUTE: &str = "/api/v1/internal/native-agent/conversations/inspect";
const INSPECT_INVOCATION_ROUTE: &str = "/api/v1/internal/native-agent/invocations/inspect";

const EXPERIMENT_CAPABILITY: &str = "native-agent-fixture-cap-2312";
const FAMILIAR_ID: &str = "familiar-alpha";
const PROJECT_ID: &str = "project-alpha";
const RUNTIME_ID: &str = "runtime-coven-agents-fixture";

fn activate_experiment(coven_home: &Path) -> Result<()> {
    let root = coven_home.join("test-fixtures");
    let dir = root.join("native-agent-experiment");
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    let enabled = dir.join("enabled");
    let cap_file = dir.join("capability");
    fs::write(&enabled, "native_agent_experiment_v1\n")?;
    fs::write(&cap_file, format!("{EXPERIMENT_CAPABILITY}\n"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&enabled, fs::Permissions::from_mode(0o600))?;
        fs::set_permissions(&cap_file, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn effect_ledger_count(coven_home: &Path) -> usize {
    let path = coven_home
        .join("test-fixtures")
        .join("native-agent-experiment")
        .join("tool-effects.jsonl");
    match fs::read_to_string(path) {
        Ok(contents) => contents
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        Err(_) => 0,
    }
}

fn turn_payload(
    conversation_id: &str,
    familiar_id: &str,
    project_id: &str,
    runtime_id: &str,
    run_id: &str,
    invocation_id: &str,
    expected_revision: u64,
    input: &str,
    scenario: Value,
) -> Value {
    json!({
        "capability": EXPERIMENT_CAPABILITY,
        "conversationId": conversation_id,
        "familiarId": familiar_id,
        "projectId": project_id,
        "runtimeId": runtime_id,
        "runId": run_id,
        "invocationId": invocation_id,
        "expectedRevision": expected_revision,
        "input": input,
        "scenario": scenario,
    })
}

fn post_turn(fixture: &ThreadsFixture, payload: &Value) -> Result<HttpResponse> {
    fixture.request("POST", TURNS_ROUTE, Some(payload))
}

fn inspect_conversation(fixture: &ThreadsFixture, conversation_id: &str) -> Result<HttpResponse> {
    fixture.request(
        "POST",
        INSPECT_CONVERSATION_ROUTE,
        Some(&json!({
            "capability": EXPERIMENT_CAPABILITY,
            "conversationId": conversation_id,
        })),
    )
}

fn inspect_invocation(fixture: &ThreadsFixture, invocation_id: &str) -> Result<HttpResponse> {
    fixture.request(
        "POST",
        INSPECT_INVOCATION_ROUTE,
        Some(&json!({
            "capability": EXPERIMENT_CAPABILITY,
            "invocationId": invocation_id,
        })),
    )
}

fn turn_one_tool_scenario() -> Value {
    json!({
        "kind": "tool_call_then_respond",
        "call_id": "call-1",
        "tool_name": "record_effect",
        "tool_arguments": { "step": 1, "marker": "turn-one" },
        "final_response": "Turn one completed with recorded effect."
    })
}

#[test]
fn real_daemon_restart_continues_conversation_without_repeating_tool_effect() -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        let conversation_id = "conv-restart-happy-path";
        let inv1 = Uuid::new_v4().to_string();
        let prompt1 = "Execute the first fixture tool step.";
        let turn1 = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-1",
                &inv1,
                0,
                prompt1,
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(turn1.status, 200, "{:?}", turn1.body);
        assert_eq!(turn1.body["disposition"], "dispatched_completed");
        assert_eq!(
            turn1.body["finalOutput"],
            "Turn one completed with recorded effect."
        );
        assert_eq!(turn1.body["toolEffectCount"], 1);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        let daemon1_instance = turn1.body["daemonProcessInstanceId"]
            .as_str()
            .expect("daemon 1 process instance id")
            .to_owned();
        assert_eq!(
            turn1.body["conversation"]["conversationId"],
            conversation_id
        );
        assert_eq!(turn1.body["conversation"]["familiarId"], FAMILIAR_ID);
        assert_eq!(turn1.body["conversation"]["projectId"], PROJECT_ID);
        assert_eq!(turn1.body["conversation"]["runtimeId"], RUNTIME_ID);
        assert_eq!(turn1.body["conversation"]["schemaVersion"], 1);
        assert_eq!(turn1.body["conversation"]["revision"], 1);
        assert_eq!(turn1.body["conversation"]["lastRunId"], "run-1");
        assert_eq!(turn1.body["conversation"]["lastInvocationId"], inv1);

        // Verify the durable invocation journal is stored separately from SQLite history.
        assert!(
            fixture.coven_home.join("native-agent-invocations").is_dir(),
            "durable invocation journal must live separately from coven.sqlite3"
        );
        let inv1_view = inspect_invocation(fixture, &inv1)?;
        assert_eq!(inv1_view.status, 200, "{:?}", inv1_view.body);
        assert_eq!(inv1_view.body["found"], true);
        assert_eq!(inv1_view.body["disposition"], "settled");
        assert_eq!(inv1_view.body["state"], "completed");

        // Verify SQLite stores canonical ordered RunItems and metadata directly.
        {
            let conn = fixture.store()?;
            let (familiar, project, runtime, schema_version, revision, last_run, last_inv): (
                String,
                String,
                String,
                i64,
                i64,
                String,
                String,
            ) = conn.query_row(
                "SELECT familiar_id, project_id, runtime_id, schema_version, revision, last_run_id, last_invocation_id
                 FROM native_agent_conversations
                 WHERE conversation_id = ?1",
                [conversation_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )?;
            assert_eq!(familiar, FAMILIAR_ID);
            assert_eq!(project, PROJECT_ID);
            assert_eq!(runtime, RUNTIME_ID);
            assert_eq!(schema_version, 1);
            assert_eq!(revision, 1);
            assert_eq!(last_run, "run-1");
            assert_eq!(last_inv, inv1);
        }

        // First daemon exits cleanly; second daemon starts against the exact same COVEN_HOME.
        fixture.stop_daemon()?;
        fixture.start_daemon()?;

        let inv2 = Uuid::new_v4().to_string();
        let prompt2 = "Continue using the persisted history without re-running the tool.";
        let turn2 = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-2",
                &inv2,
                1,
                prompt2,
                json!({
                    "kind": "direct_respond",
                    "final_response": "Continued cleanly across daemon restart."
                }),
            ),
        )?;
        assert_eq!(turn2.status, 200, "{:?}", turn2.body);
        assert_eq!(turn2.body["disposition"], "dispatched_completed");
        assert_eq!(
            turn2.body["finalOutput"],
            "Continued cleanly across daemon restart."
        );
        assert_eq!(turn2.body["conversation"]["revision"], 2);
        assert_eq!(turn2.body["conversation"]["lastRunId"], "run-2");
        assert_eq!(turn2.body["conversation"]["lastInvocationId"], inv2);
        assert_eq!(turn2.body["toolEffectCount"], 1);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        let daemon2_instance = turn2.body["daemonProcessInstanceId"]
            .as_str()
            .expect("daemon 2 process instance id");
        assert_ne!(
            daemon1_instance, daemon2_instance,
            "restarted daemon must run with a fresh process_instance_id"
        );

        // Verify the continued model request saw the exact canonical 5-item sequence.
        let model_requests = turn2.body["capturedModelRequests"]
            .as_array()
            .expect("capturedModelRequests array");
        assert_eq!(model_requests.len(), 1);
        let expected_items = json!([
            {
                "type": "user_message",
                "content": prompt1
            },
            {
                "type": "tool_call",
                "agent": FAMILIAR_ID,
                "call": {
                    "id": "call-1",
                    "name": "record_effect",
                    "arguments": { "step": 1, "marker": "turn-one" }
                }
            },
            {
                "type": "tool_result",
                "agent": FAMILIAR_ID,
                "call_id": "call-1",
                "tool": "record_effect",
                "output": {
                    "recorded": true,
                    "callId": "call-1",
                    "effectSequence": 1,
                    "arguments": { "step": 1, "marker": "turn-one" }
                }
            },
            {
                "type": "assistant_message",
                "agent": FAMILIAR_ID,
                "content": "Turn one completed with recorded effect."
            },
            {
                "type": "user_message",
                "content": prompt2
            }
        ]);
        assert_eq!(model_requests[0]["items"], expected_items);

        // Persisted history now holds all 6 canonical items in sequence order.
        let inspected = inspect_conversation(fixture, conversation_id)?;
        assert_eq!(inspected.status, 200, "{:?}", inspected.body);
        assert_eq!(inspected.body["conversation"]["revision"], 2);
        let stored_items = inspected.body["items"].as_array().expect("stored items");
        assert_eq!(stored_items.len(), 6);
        assert_eq!(stored_items[0]["seq"], 0);
        assert_eq!(stored_items[0]["item"]["type"], "user_message");
        assert_eq!(stored_items[1]["seq"], 1);
        assert_eq!(stored_items[1]["item"]["type"], "tool_call");
        assert_eq!(stored_items[2]["seq"], 2);
        assert_eq!(stored_items[2]["item"]["type"], "tool_result");
        assert_eq!(stored_items[3]["seq"], 3);
        assert_eq!(stored_items[3]["item"]["type"], "assistant_message");
        assert_eq!(stored_items[4]["seq"], 4);
        assert_eq!(stored_items[4]["item"]["type"], "user_message");
        assert_eq!(stored_items[5]["seq"], 5);
        assert_eq!(stored_items[5]["item"]["type"], "assistant_message");
        assert_eq!(
            stored_items[5]["item"]["content"],
            "Continued cleanly across daemon restart."
        );
        Ok(())
    })
}

#[test]
fn real_daemon_stale_revision_and_binding_mismatches_fail_without_mutation() -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        let conversation_id = "conv-restart-binding-guard";
        let inv1 = Uuid::new_v4().to_string();
        let turn1 = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-1",
                &inv1,
                0,
                "Initial tool turn.",
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(turn1.status, 200, "{:?}", turn1.body);
        assert_eq!(turn1.body["conversation"]["revision"], 1);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        fixture.stop_daemon()?;
        fixture.start_daemon()?;

        // Stale revisions (behind and ahead) must fail closed before any model turn.
        for stale_rev in [0_u64, 2_u64] {
            let inv = Uuid::new_v4().to_string();
            let response = post_turn(
                fixture,
                &turn_payload(
                    conversation_id,
                    FAMILIAR_ID,
                    PROJECT_ID,
                    RUNTIME_ID,
                    "run-stale",
                    &inv,
                    stale_rev,
                    "Should be rejected for stale revision.",
                    json!({
                        "kind": "direct_respond",
                        "final_response": "must not run"
                    }),
                ),
            )?;
            assert_eq!(response.status, 409, "{:?}", response.body);
            assert_eq!(response.body["error"]["code"], "stale_revision");
            assert_eq!(
                response.body["error"]["details"]["expectedRevision"],
                stale_rev
            );
            assert_eq!(response.body["error"]["details"]["actualRevision"], 1);
            assert_eq!(response.body["error"]["details"]["disposition"], "rejected");
            assert_eq!(
                response.body["error"]["details"]["capturedModelRequests"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );
        }

        // Familiar, project, and runtime mismatches must fail closed without mutation.
        for (field, familiar, project, runtime) in [
            ("familiar_id", "familiar-beta", PROJECT_ID, RUNTIME_ID),
            ("project_id", FAMILIAR_ID, "project-beta", RUNTIME_ID),
            ("runtime_id", FAMILIAR_ID, PROJECT_ID, "runtime-other"),
        ] {
            let inv = Uuid::new_v4().to_string();
            let response = post_turn(
                fixture,
                &turn_payload(
                    conversation_id,
                    familiar,
                    project,
                    runtime,
                    "run-mismatch",
                    &inv,
                    1,
                    "Should be rejected for binding mismatch.",
                    json!({
                        "kind": "direct_respond",
                        "final_response": "must not run"
                    }),
                ),
            )?;
            assert_eq!(response.status, 409, "{field}: {:?}", response.body);
            assert_eq!(response.body["error"]["code"], "binding_mismatch");
            assert_eq!(response.body["error"]["details"]["field"], field);
            assert_eq!(response.body["error"]["details"]["disposition"], "rejected");
            assert_eq!(
                response.body["error"]["details"]["capturedModelRequests"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );
        }

        // Verify history, metadata, revision, and tool effect count are completely untouched.
        let inspected = inspect_conversation(fixture, conversation_id)?;
        assert_eq!(inspected.status, 200, "{:?}", inspected.body);
        assert_eq!(inspected.body["conversation"]["revision"], 1);
        assert_eq!(inspected.body["conversation"]["lastRunId"], "run-1");
        assert_eq!(inspected.body["conversation"]["lastInvocationId"], inv1);
        assert_eq!(inspected.body["items"].as_array().unwrap().len(), 4);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        // A valid continuation with the true bindings and revision still succeeds cleanly.
        let inv_ok = Uuid::new_v4().to_string();
        let valid = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-2",
                &inv_ok,
                1,
                "Continue with valid bindings.",
                json!({
                    "kind": "direct_respond",
                    "final_response": "Valid continuation succeeded."
                }),
            ),
        )?;
        assert_eq!(valid.status, 200, "{:?}", valid.body);
        assert_eq!(valid.body["conversation"]["revision"], 2);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);
        Ok(())
    })
}

#[test]
fn real_daemon_rejects_reused_tool_call_id_before_tool_execution_after_restart() -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        let conversation_id = "conv-restart-dup-tool-call";
        let inv1 = Uuid::new_v4().to_string();
        let turn1 = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-1",
                &inv1,
                0,
                "Run initial tool call-1.",
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(turn1.status, 200, "{:?}", turn1.body);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        fixture.stop_daemon()?;
        fixture.start_daemon()?;

        // Model attempts to reuse call-1 loaded from daemon-owned SQLite history.
        let inv_dup = Uuid::new_v4().to_string();
        let dup = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-dup",
                &inv_dup,
                1,
                "Attempt to reuse call-1.",
                json!({
                    "kind": "tool_call_then_respond",
                    "call_id": "call-1",
                    "tool_name": "record_effect",
                    "tool_arguments": { "step": 2, "duplicate": true },
                    "final_response": "must never reach final response"
                }),
            ),
        )?;
        assert_eq!(dup.status, 409, "{:?}", dup.body);
        assert_eq!(dup.body["error"]["code"], "duplicate_tool_call_id");
        assert_eq!(dup.body["error"]["details"]["callId"], "call-1");
        assert_eq!(dup.body["error"]["details"]["disposition"], "failed");
        assert_eq!(dup.body["error"]["details"]["toolEffectCount"], 1);
        assert_eq!(
            effect_ledger_count(&fixture.coven_home),
            1,
            "reused tool-call ID must be rejected before tool execution"
        );

        let inspected = inspect_conversation(fixture, conversation_id)?;
        assert_eq!(inspected.status, 200, "{:?}", inspected.body);
        assert_eq!(inspected.body["conversation"]["revision"], 1);
        assert_eq!(inspected.body["items"].as_array().unwrap().len(), 4);

        // A fresh tool-call ID on the same conversation still succeeds cleanly.
        let inv_fresh = Uuid::new_v4().to_string();
        let fresh = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-2",
                &inv_fresh,
                1,
                "Run fresh tool call-2.",
                json!({
                    "kind": "tool_call_then_respond",
                    "call_id": "call-2",
                    "tool_name": "record_effect",
                    "tool_arguments": { "step": 2 },
                    "final_response": "Fresh tool call completed."
                }),
            ),
        )?;
        assert_eq!(fresh.status, 200, "{:?}", fresh.body);
        assert_eq!(fresh.body["conversation"]["revision"], 2);
        assert_eq!(fresh.body["toolEffectCount"], 2);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 2);
        Ok(())
    })
}

#[test]
fn real_daemon_distinguishes_completed_replay_refusal_and_recovery_required_across_restart(
) -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        let conversation_id = "conv-restart-dispositions";
        let inv_completed = Uuid::new_v4().to_string();
        let completed_payload = turn_payload(
            conversation_id,
            FAMILIAR_ID,
            PROJECT_ID,
            RUNTIME_ID,
            "run-1",
            &inv_completed,
            0,
            "Complete turn one cleanly.",
            turn_one_tool_scenario(),
        );
        let turn1 = post_turn(fixture, &completed_payload)?;
        assert_eq!(turn1.status, 200, "{:?}", turn1.body);
        assert_eq!(turn1.body["disposition"], "dispatched_completed");
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        // Pre-turn refusal (stale revision) settles as `rejected`.
        let inv_rejected = Uuid::new_v4().to_string();
        let rejected_payload = turn_payload(
            conversation_id,
            FAMILIAR_ID,
            PROJECT_ID,
            RUNTIME_ID,
            "run-rejected",
            &inv_rejected,
            9,
            "Rejected before turn one.",
            json!({ "kind": "direct_respond", "final_response": "unused" }),
        );
        let rejected = post_turn(fixture, &rejected_payload)?;
        assert_eq!(rejected.status, 409, "{:?}", rejected.body);
        assert_eq!(rejected.body["error"]["code"], "stale_revision");
        assert_eq!(rejected.body["error"]["details"]["disposition"], "rejected");

        // In-flight tool cancellation without NotStarted proof settles as TerminationUnknown -> RecoveryRequired.
        let inv_unknown = Uuid::new_v4().to_string();
        let unknown_payload = turn_payload(
            conversation_id,
            FAMILIAR_ID,
            PROJECT_ID,
            RUNTIME_ID,
            "run-unknown",
            &inv_unknown,
            1,
            "Interrupt while tool is running.",
            json!({
                "kind": "cancel_during_tool_unknown",
                "call_id": "call-unknown",
                "tool_name": "record_effect",
                "tool_arguments": { "step": "unknown" }
            }),
        );
        let unknown = post_turn(fixture, &unknown_payload)?;
        assert_eq!(unknown.status, 409, "{:?}", unknown.body);
        assert_eq!(unknown.body["error"]["code"], "recovery_required");
        assert_eq!(
            unknown.body["error"]["details"]["disposition"],
            "recovery_required"
        );
        assert_eq!(
            unknown.body["error"]["details"]["invocation"]["state"]["type"],
            "termination_unknown"
        );
        assert_eq!(effect_ledger_count(&fixture.coven_home), 2);

        // Restart the daemon cleanly against the same COVEN_HOME.
        fixture.stop_daemon()?;
        fixture.start_daemon()?;

        // 1. Completed invocation replay: returns replayed/completed with zero new execution.
        let replay = post_turn(fixture, &completed_payload)?;
        assert_eq!(replay.status, 200, "{:?}", replay.body);
        assert_eq!(replay.body["disposition"], "replayed");
        assert_eq!(replay.body["replayedState"], "completed");
        assert_eq!(
            replay.body["capturedModelRequests"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(effect_ledger_count(&fixture.coven_home), 2);

        // 2. Refusal on conflicting input or binding under the same invocation ID.
        let conflict_input = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-1",
                &inv_completed,
                0,
                "Tampered input on existing invocation id.",
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(conflict_input.status, 409, "{:?}", conflict_input.body);
        assert_eq!(conflict_input.body["error"]["code"], "invocation_conflict");
        assert_eq!(
            conflict_input.body["error"]["details"]["disposition"],
            "refused"
        );

        let conflict_binding = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                "project-tampered",
                RUNTIME_ID,
                "run-1",
                &inv_completed,
                0,
                "Complete turn one cleanly.",
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(conflict_binding.status, 409, "{:?}", conflict_binding.body);
        assert_eq!(
            conflict_binding.body["error"]["code"],
            "invocation_conflict"
        );
        assert_eq!(
            conflict_binding.body["error"]["details"]["disposition"],
            "refused"
        );

        // 3. Replaying the rejected invocation remains distinct from completed replay.
        let replay_rejected = post_turn(fixture, &rejected_payload)?;
        assert_eq!(replay_rejected.status, 200, "{:?}", replay_rejected.body);
        assert_eq!(replay_rejected.body["disposition"], "replayed");
        assert_eq!(replay_rejected.body["replayedState"], "rejected");

        // 4. Uncertain execution stays RecoveryRequired across restart and never re-runs.
        let retry_unknown = post_turn(fixture, &unknown_payload)?;
        assert_eq!(retry_unknown.status, 409, "{:?}", retry_unknown.body);
        assert_eq!(retry_unknown.body["error"]["code"], "recovery_required");
        assert_eq!(
            retry_unknown.body["error"]["details"]["disposition"],
            "recovery_required"
        );
        assert_eq!(
            retry_unknown.body["error"]["details"]["invocation"]["state"]["type"],
            "termination_unknown"
        );
        assert_eq!(
            retry_unknown.body["error"]["details"]["capturedModelRequests"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(effect_ledger_count(&fixture.coven_home), 2);

        let inspected_inv = inspect_invocation(fixture, &inv_unknown)?;
        assert_eq!(inspected_inv.status, 200, "{:?}", inspected_inv.body);
        assert_eq!(inspected_inv.body["disposition"], "recovery_required");
        assert_eq!(inspected_inv.body["state"], "termination_unknown");

        // Conversation history was never partially mutated by the interrupted turn.
        let inspected_conv = inspect_conversation(fixture, conversation_id)?;
        assert_eq!(inspected_conv.status, 200, "{:?}", inspected_conv.body);
        assert_eq!(inspected_conv.body["conversation"]["revision"], 1);
        assert_eq!(inspected_conv.body["items"].as_array().unwrap().len(), 4);
        Ok(())
    })
}

#[test]
fn real_daemon_fails_closed_on_malformed_run_item_and_unsupported_schema_version() -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        for conv in [
            "conv-corrupt-item",
            "conv-corrupt-header-schema",
            "conv-corrupt-item-schema",
        ] {
            let inv = Uuid::new_v4().to_string();
            let res = post_turn(
                fixture,
                &turn_payload(
                    conv,
                    FAMILIAR_ID,
                    PROJECT_ID,
                    RUNTIME_ID,
                    "run-1",
                    &inv,
                    0,
                    "Seed valid history.",
                    turn_one_tool_scenario(),
                ),
            )?;
            assert_eq!(res.status, 200, "{conv}: {:?}", res.body);
        }

        fixture.stop_daemon()?;

        // Inject malformed RunItem JSON and unsupported schema versions directly into SQLite.
        {
            let conn = rusqlite::Connection::open(fixture.coven_home.join("coven.sqlite3"))?;
            conn.execute(
                "UPDATE native_agent_conversation_items
                 SET item_json = '{malformed-json'
                 WHERE conversation_id = 'conv-corrupt-item' AND seq = 1",
                [],
            )?;
            conn.execute(
                "UPDATE native_agent_conversations
                 SET schema_version = 42
                 WHERE conversation_id = 'conv-corrupt-header-schema'",
                [],
            )?;
            conn.execute(
                "UPDATE native_agent_conversation_items
                 SET schema_version = 43
                 WHERE conversation_id = 'conv-corrupt-item-schema' AND seq = 2",
                [],
            )?;
        }

        fixture.start_daemon()?;

        let malformed_turn = post_turn(
            fixture,
            &turn_payload(
                "conv-corrupt-item",
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-2",
                &Uuid::new_v4().to_string(),
                1,
                "Should fail closed on malformed RunItem.",
                json!({ "kind": "direct_respond", "final_response": "must not run" }),
            ),
        )?;
        assert_eq!(malformed_turn.status, 422, "{:?}", malformed_turn.body);
        assert_eq!(malformed_turn.body["error"]["code"], "malformed_run_item");
        assert_eq!(malformed_turn.body["error"]["details"]["seq"], 1);
        assert_eq!(
            malformed_turn.body["error"]["details"]["capturedModelRequests"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        let malformed_inspect = inspect_conversation(fixture, "conv-corrupt-item")?;
        assert_eq!(
            malformed_inspect.status, 422,
            "{:?}",
            malformed_inspect.body
        );
        assert_eq!(
            malformed_inspect.body["error"]["code"],
            "malformed_run_item"
        );

        for (conv, expected_version) in [
            ("conv-corrupt-header-schema", 42_i64),
            ("conv-corrupt-item-schema", 43_i64),
        ] {
            let res = post_turn(
                fixture,
                &turn_payload(
                    conv,
                    FAMILIAR_ID,
                    PROJECT_ID,
                    RUNTIME_ID,
                    "run-2",
                    &Uuid::new_v4().to_string(),
                    1,
                    "Should fail closed on unsupported schema version.",
                    json!({ "kind": "direct_respond", "final_response": "must not run" }),
                ),
            )?;
            assert_eq!(res.status, 422, "{conv}: {:?}", res.body);
            assert_eq!(res.body["error"]["code"], "unsupported_schema_version");
            assert_eq!(
                res.body["error"]["details"]["foundSchemaVersion"],
                expected_version
            );
            assert_eq!(res.body["error"]["details"]["supportedSchemaVersion"], 1);
            assert_eq!(
                res.body["error"]["details"]["capturedModelRequests"]
                    .as_array()
                    .unwrap()
                    .len(),
                0
            );

            let inspected = inspect_conversation(fixture, conv)?;
            assert_eq!(inspected.status, 422, "{conv}: {:?}", inspected.body);
            assert_eq!(
                inspected.body["error"]["code"],
                "unsupported_schema_version"
            );
        }
        Ok(())
    })
}

#[test]
fn real_daemon_cancellation_before_settlement_has_explicit_restart_behavior() -> Result<()> {
    run_journey(|fixture| {
        activate_experiment(&fixture.coven_home)?;

        let conversation_id = "conv-restart-cancellation";
        let inv1 = Uuid::new_v4().to_string();
        let turn1 = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-1",
                &inv1,
                0,
                "Seed turn one before cancellation scenarios.",
                turn_one_tool_scenario(),
            ),
        )?;
        assert_eq!(turn1.status, 200, "{:?}", turn1.body);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);
        let daemon1_instance = turn1.body["daemonProcessInstanceId"]
            .as_str()
            .expect("daemon 1 process instance id")
            .to_owned();

        // Branch A: clean cancellation before tool dispatch settles as `cancelled` with zero mutation.
        let inv_cancelled = Uuid::new_v4().to_string();
        let cancelled_payload = turn_payload(
            conversation_id,
            FAMILIAR_ID,
            PROJECT_ID,
            RUNTIME_ID,
            "run-cancel-clean",
            &inv_cancelled,
            1,
            "Cancel before tool dispatch.",
            json!({
                "kind": "cancel_before_tool",
                "call_id": "call-never-dispatched",
                "tool_name": "record_effect",
                "tool_arguments": { "step": "cancelled" }
            }),
        );
        let cancelled = post_turn(fixture, &cancelled_payload)?;
        assert_eq!(cancelled.status, 409, "{:?}", cancelled.body);
        assert_eq!(cancelled.body["error"]["code"], "invocation_cancelled");
        assert_eq!(
            cancelled.body["error"]["details"]["disposition"],
            "cancelled"
        );
        assert_eq!(
            cancelled.body["error"]["details"]["invocation"]["state"]["type"],
            "cancelled"
        );
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        // Branch B: cancellation whose journal settlement write fails leaves `running` on disk.
        let inv_unsettled = Uuid::new_v4().to_string();
        let unsettled_payload = turn_payload(
            conversation_id,
            FAMILIAR_ID,
            PROJECT_ID,
            RUNTIME_ID,
            "run-cancel-unsettled",
            &inv_unsettled,
            1,
            "Cancel with interrupted settlement write.",
            json!({
                "kind": "cancel_before_settlement_write",
                "call_id": "call-unsettled",
                "tool_name": "record_effect",
                "tool_arguments": { "step": "unsettled" }
            }),
        );
        let unsettled = post_turn(fixture, &unsettled_payload)?;
        assert_eq!(unsettled.status, 409, "{:?}", unsettled.body);
        assert_eq!(unsettled.body["error"]["code"], "settlement_failed");
        assert_eq!(unsettled.body["error"]["details"]["recoveryRequired"], true);
        assert_eq!(unsettled.body["error"]["details"]["runCancelled"], true);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        // Restart daemon cleanly against the exact same COVEN_HOME.
        fixture.stop_daemon()?;
        fixture.start_daemon()?;

        // Branch A after restart: settled `cancelled` invocation replays cleanly without re-running.
        let inv_cancelled_view = inspect_invocation(fixture, &inv_cancelled)?;
        assert_eq!(
            inv_cancelled_view.status, 200,
            "{:?}",
            inv_cancelled_view.body
        );
        assert_eq!(inv_cancelled_view.body["disposition"], "settled");
        assert_eq!(inv_cancelled_view.body["state"], "cancelled");

        let replayed_cancelled = post_turn(fixture, &cancelled_payload)?;
        assert_eq!(
            replayed_cancelled.status, 200,
            "{:?}",
            replayed_cancelled.body
        );
        assert_eq!(replayed_cancelled.body["disposition"], "replayed");
        assert_eq!(replayed_cancelled.body["replayedState"], "cancelled");
        assert_eq!(
            replayed_cancelled.body["capturedModelRequests"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // Branch B after restart: unsettled `running` record from daemon 1 requires recovery.
        let inv_unsettled_view = inspect_invocation(fixture, &inv_unsettled)?;
        assert_eq!(
            inv_unsettled_view.status, 200,
            "{:?}",
            inv_unsettled_view.body
        );
        let daemon2_instance = inv_unsettled_view.body["daemonProcessInstanceId"]
            .as_str()
            .expect("daemon 2 process instance id");
        assert_ne!(daemon1_instance, daemon2_instance);
        assert_eq!(inv_unsettled_view.body["disposition"], "recovery_required");
        assert_eq!(inv_unsettled_view.body["state"], "running");
        assert_eq!(
            inv_unsettled_view.body["record"]["attempt"]["process_instance_id"],
            daemon1_instance
        );

        let retry_unsettled = post_turn(fixture, &unsettled_payload)?;
        assert_eq!(retry_unsettled.status, 409, "{:?}", retry_unsettled.body);
        assert_eq!(retry_unsettled.body["error"]["code"], "recovery_required");
        assert_eq!(
            retry_unsettled.body["error"]["details"]["disposition"],
            "recovery_required"
        );
        assert_eq!(
            retry_unsettled.body["error"]["details"]["invocation"]["state"]["type"],
            "running"
        );
        assert_eq!(
            retry_unsettled.body["error"]["details"]["capturedModelRequests"]
                .as_array()
                .unwrap()
                .len(),
            0
        );
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);

        // Neither cancelled attempt mutated history; a new invocation continues cleanly at revision 1.
        let inspected_before = inspect_conversation(fixture, conversation_id)?;
        assert_eq!(inspected_before.status, 200, "{:?}", inspected_before.body);
        assert_eq!(inspected_before.body["conversation"]["revision"], 1);
        assert_eq!(inspected_before.body["items"].as_array().unwrap().len(), 4);

        let inv_continue = Uuid::new_v4().to_string();
        let continued = post_turn(
            fixture,
            &turn_payload(
                conversation_id,
                FAMILIAR_ID,
                PROJECT_ID,
                RUNTIME_ID,
                "run-after-cancel",
                &inv_continue,
                1,
                "Continue cleanly after cancelled attempts.",
                json!({
                    "kind": "direct_respond",
                    "final_response": "Continued cleanly after restart."
                }),
            ),
        )?;
        assert_eq!(continued.status, 200, "{:?}", continued.body);
        assert_eq!(continued.body["conversation"]["revision"], 2);
        assert_eq!(effect_ledger_count(&fixture.coven_home), 1);
        Ok(())
    })
}
