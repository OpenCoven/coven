use super::*;
use std::collections::VecDeque;

use coven_client::HealthCapabilities;

#[test]
fn familiar_ids_are_exact_and_cannot_change_the_generated_scope() {
    for invalid in [
        "",
        "Nova",
        " nova",
        "nova ",
        "nova:main",
        "../nova",
        "nova&scope=other",
        "nøva",
    ] {
        assert!(
            validate_familiar_id(invalid).is_err(),
            "accepted {invalid:?}"
        );
    }
    assert!(validate_familiar_id(&"n".repeat(101)).is_err());
    for valid in ["nova", "kitty-2", "cody_research"] {
        assert!(validate_familiar_id(valid).is_ok());
    }
}

fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}
    }})
}

fn ready(phase: &mut Phase) {
    let mut no_tools = |_: &str, _: Value| panic!("negotiation invoked a daemon tool");
    let response = handle_rpc(initialize(), phase, &mut no_tools).unwrap();
    assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
    assert!(handle_rpc(
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        phase,
        &mut no_tools
    )
    .is_none());
}

#[test]
fn handshake_is_offline_and_tools_require_completed_initialization() {
    let mut phase = Phase::New;
    let mut no_tools = |_: &str, _: Value| panic!("discovery invoked a daemon tool");
    let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    assert_eq!(
        handle_rpc(list.clone(), &mut phase, &mut no_tools).unwrap()["error"]["code"],
        -32002
    );
    handle_rpc(initialize(), &mut phase, &mut no_tools);
    assert_eq!(
        handle_rpc(list.clone(), &mut phase, &mut no_tools).unwrap()["error"]["code"],
        -32002
    );
    handle_rpc(
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        &mut phase,
        &mut no_tools,
    );
    let tools = handle_rpc(list, &mut phase, &mut no_tools).unwrap();
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 5);
    assert!(tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|tool| tool["inputSchema"]["additionalProperties"] == false));
}

#[test]
fn tools_list_accepts_standard_client_metadata_and_null_initial_cursor() {
    let mut phase = Phase::New;
    ready(&mut phase);
    let mut no_tools = |_: &str, _: Value| panic!("tool discovery invoked a daemon tool");
    for params in [
        json!({}),
        json!({"cursor":null}),
        json!({"_meta":{"progressToken":0}}),
        json!({"cursor":null,"_meta":{"progressToken":"list-1","com.openai/request":{"origin":"codex"}}}),
    ] {
        let response = handle_rpc(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":params}),
            &mut phase,
            &mut no_tools,
        )
        .unwrap();
        assert!(response.get("error").is_none(), "{response}");
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 5);
    }
    for params in [
        json!({"cursor":"next"}),
        json!({"cursor":""}),
        json!({"cursor":false}),
        json!({"_meta":"not an object"}),
        json!({"limit":100}),
    ] {
        let response = handle_rpc(
            json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":params}),
            &mut phase,
            &mut no_tools,
        )
        .unwrap();
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
}

#[test]
fn notifications_and_invalid_ids_never_dispatch_a_tool() {
    let mut phase = Phase::New;
    ready(&mut phase);
    let mut no_tools = |_: &str, _: Value| panic!("notification dispatched a mutation");
    let mut request = json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"send_familiar_message","arguments":{}}});
    assert!(handle_rpc(request.clone(), &mut phase, &mut no_tools).is_none());
    for id in [Value::Null, json!({}), json!([]), json!(1.5)] {
        request["id"] = id;
        assert_eq!(
            handle_rpc(request.clone(), &mut phase, &mut no_tools).unwrap()["error"]["code"],
            -32600
        );
    }
}

#[test]
fn oversize_frame_is_rejected_without_unbounded_draining_or_dispatch() {
    let input = std::io::Cursor::new(vec![b'x'; MAX_FRAME_BYTES + 2]);
    let mut output = Vec::new();
    serve(input, &mut output, |_, _| {
        panic!("oversize input invoked a tool")
    })
    .unwrap();
    let response: Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(response["error"]["code"], -32600);
    assert!(output.len() < 1024);
}

#[test]
fn every_tool_rejects_unknown_authority_and_transport_fields() {
    for (name, mut args) in [
        ("coven_status", json!({})),
        ("list_familiars", json!({})),
        ("get_familiar_conversation", json!({"familiar_id":"nova"})),
        (
            "send_familiar_message",
            json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":"/tmp"}),
        ),
        (
            "read_familiar_events",
            json!({"familiar_id":"nova","session_id":"session-1"}),
        ),
    ] {
        args["scope"] = json!("instance:main");
        assert!(
            parse_action(name, args.clone()).is_err(),
            "{name} accepted scope"
        );
        args.as_object_mut().unwrap().remove("scope");
        args["url"] = json!("http://127.0.0.1:8000");
        assert!(parse_action(name, args).is_err(), "{name} accepted a URL");
    }
}

#[test]
fn selectors_message_limits_and_event_bounds_fail_before_discovery() {
    for args in [
        json!({"familiar_id":"nova","message":" ","harness":"codex","project_root":"/tmp"}),
        json!({"familiar_id":"nova","message":"x".repeat(MAX_MESSAGE_BYTES + 1),"harness":"codex","project_root":"/tmp"}),
        json!({"familiar_id":"nova","message":"hi","harness":"copilot","project_root":"/tmp"}),
        json!({"familiar_id":"nova","message":"hi","harness":"codex","project_root":"relative"}),
    ] {
        assert!(parse_action("send_familiar_message", args).is_err());
    }
    for args in [
        json!({"familiar_id":"nova","session_id":"s?other=1"}),
        json!({"familiar_id":"nova","session_id":"s","after_seq":-1}),
        json!({"familiar_id":"nova","session_id":"s","limit":201}),
        json!({"familiar_id":"nova","session_id":"s","limit":0}),
    ] {
        assert!(parse_action("read_familiar_events", args).is_err());
    }
}

struct FakePeer {
    responses: VecDeque<Result<DaemonHttpResponse, ClientError>>,
    calls: Vec<(&'static str, String, Option<Value>)>,
    events_available: bool,
}

impl FakePeer {
    fn new(responses: Vec<(u16, Value)>) -> Self {
        Self {
            responses: responses
                .into_iter()
                .map(|(status, value)| {
                    Ok(DaemonHttpResponse {
                        status,
                        body: serde_json::to_vec(&value).unwrap(),
                    })
                })
                .collect(),
            calls: Vec::new(),
            events_available: true,
        }
    }
}

impl Peer for FakePeer {
    fn health(&mut self) -> Result<Health, ClientError> {
        Ok(Health {
            ok: true,
            api_version: "coven.daemon.v1".to_owned(),
            coven_version: "test".to_owned(),
            capabilities: HealthCapabilities {
                sessions: true,
                events: self.events_available,
                event_cursor: Some("sequence".to_owned()),
                structured_errors: true,
                ..HealthCapabilities::default()
            },
        })
    }
    fn request(
        &mut self,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<DaemonHttpResponse, ClientError> {
        self.calls.push((method, path.to_owned(), body.cloned()));
        self.responses
            .pop_front()
            .expect("unexpected daemon request")
    }
}

fn roster() -> Value {
    json!([{"id":"nova","display_name":"Nova","role":"Companion","status":"offline","active_sessions":0}])
}
fn session() -> Value {
    json!({"id":"s-1","familiar_id":"nova","status":"running"})
}
fn event(seq: i64) -> Value {
    json!({"seq":seq,"id":format!("e-{seq}"),"session_id":"s-1","kind":"output","payload_json":"{\"data\":\"hello\"}","created_at":"now"})
}

#[test]
fn roster_does_not_present_placeholder_activity_as_live_status() {
    let mut peer = FakePeer::new(vec![(200, roster())]);
    let result = execute(Action::List, &mut peer).unwrap();
    assert_eq!(result["familiars"][0]["id"], "nova");
    assert!(result["familiars"][0].get("status").is_none());
    assert!(result["familiars"][0].get("active_sessions").is_none());
}

#[test]
fn unknown_and_duplicate_roster_ids_never_reach_chat_routes() {
    for (entries, code) in [
        (json!([]), "unknown_familiar"),
        (json!([{"id":"nova"},{"id":"nova"}]), "ambiguous_roster"),
    ] {
        let mut peer = FakePeer::new(vec![(200, entries)]);
        let error = execute(
            Action::Conversation(FamiliarArgs {
                familiar_id: "nova".to_owned(),
            }),
            &mut peer,
        )
        .unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(peer.calls.len(), 1);
    }
}

#[test]
fn capability_refusal_precedes_roster_and_mutation() {
    let mut peer = FakePeer::new(vec![]);
    peer.events_available = false;
    let action = parse_action(
        "read_familiar_events",
        json!({"familiar_id":"nova","session_id":"s-1"}),
    )
    .unwrap();
    assert_eq!(
        execute(action, &mut peer).unwrap_err().code,
        "capability_unavailable"
    );
    assert!(peer.calls.is_empty());
}

#[test]
fn cross_familiar_session_refuses_before_reading_any_events() {
    let mut other = session();
    other["familiar_id"] = json!("kitty");
    let mut peer = FakePeer::new(vec![(200, roster()), (200, other)]);
    let action = parse_action(
        "read_familiar_events",
        json!({"familiar_id":"nova","session_id":"s-1"}),
    )
    .unwrap();
    assert_eq!(
        execute(action, &mut peer).unwrap_err().code,
        "familiar_binding_mismatch"
    );
    assert_eq!(peer.calls.len(), 2);
    assert!(!peer
        .calls
        .iter()
        .any(|(_, path, _)| path.contains("events?")));
}

#[test]
fn scope_owned_by_another_familiar_is_never_exposed_as_the_requested_one() {
    let body = json!({"mainSession":{"scopeKey":"familiar:nova:main","familiarId":"kitty"},"currentSession":null});
    let mut peer = FakePeer::new(vec![(200, roster()), (200, body)]);
    let error = execute(
        Action::Conversation(FamiliarArgs {
            familiar_id: "nova".to_owned(),
        }),
        &mut peer,
    )
    .unwrap_err();
    assert_eq!(error.code, "familiar_binding_mismatch");
}

#[test]
fn nonexistent_main_session_is_observed_without_creating_one() {
    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (404, json!({"error":{"code":"main_session_not_found"}})),
    ]);
    let result = execute(
        Action::Conversation(FamiliarArgs {
            familiar_id: "nova".to_owned(),
        }),
        &mut peer,
    )
    .unwrap();
    assert_eq!(result["state"], "not_started");
    assert!(peer.calls.iter().all(|(method, _, _)| *method == "GET"));
}

#[test]
fn event_cursor_and_identity_must_match_before_exposing_a_page() {
    for body in [
        json!({"events":[event(2)],"nextCursor":{"afterSeq":3},"hasMore":false}),
        json!({"events":[event(2),event(1)],"nextCursor":{"afterSeq":1},"hasMore":false}),
        json!({"events":[],"nextCursor":null,"hasMore":true}),
        json!({"events":[{"seq":2,"session_id":"other","payload_json":"{}"}],"nextCursor":{"afterSeq":2},"hasMore":false}),
    ] {
        let mut peer = FakePeer::new(vec![(200, roster()), (200, session()), (200, body)]);
        let action = parse_action(
            "read_familiar_events",
            json!({"familiar_id":"nova","session_id":"s-1","after_seq":0}),
        )
        .unwrap();
        assert_eq!(
            execute(action, &mut peer).unwrap_err().code,
            "invalid_daemon_response"
        );
    }
    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (200, session()),
        (
            200,
            json!({"events":[event(2)],"nextCursor":{"afterSeq":2},"hasMore":false}),
        ),
    ]);
    let action = parse_action(
        "read_familiar_events",
        json!({"familiar_id":"nova","session_id":"s-1","after_seq":0}),
    )
    .unwrap();
    let result = execute(action, &mut peer).unwrap();
    assert_eq!(result["next_cursor"]["afterSeq"], 2);
    assert_eq!(result["session_status"], "running");
    assert_eq!(
        result["events"][0]["payload_json"],
        event(2)["payload_json"]
    );
}

#[test]
fn ambiguous_post_transport_failure_is_not_replayed() {
    let project = tempfile::tempdir().unwrap();
    let mut peer = FakePeer::new(vec![(200, roster())]);
    peer.responses
        .push_back(Err(ClientError::InvalidHttpResponse(
            "no response".to_owned(),
        )));
    let action = parse_action("send_familiar_message", json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":project.path()})).unwrap();
    let result = tool_result(execute(action, &mut peer));
    assert!(result["isError"].as_bool().unwrap());
    assert_eq!(result["structuredContent"]["state"], "delivery_unknown");
    assert_eq!(result["structuredContent"]["retry_safe"], false);
    assert_eq!(
        peer.calls
            .iter()
            .filter(|(method, _, _)| *method == "POST")
            .count(),
        1
    );
}

#[test]
fn main_session_changed_after_launch_is_unknown_without_forwarding_a_retry_hint() {
    let project = tempfile::tempdir().unwrap();
    let args = json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":project.path()});
    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (
            409,
            json!({"error":{
                "code":"main_session_changed",
                "message":"The main session changed while this turn was launching; the launched session was stopped. Retry the turn.",
                "details":{"scopeKey":"familiar:nova:main","stoppedSessionId":"s-1"}
            }}),
        ),
    ]);
    let action = parse_action("send_familiar_message", args.clone()).unwrap();
    let result = tool_result(execute(action, &mut peer));
    assert_eq!(result["isError"], true);
    assert_eq!(result["structuredContent"]["state"], "delivery_unknown");
    assert_eq!(result["structuredContent"]["retry_safe"], false);
    assert!(!result.to_string().contains("Retry the turn."));
    assert_eq!(
        peer.calls
            .iter()
            .filter(|(method, _, _)| *method == "POST")
            .count(),
        1
    );

    // The existing pointer mismatch is refused before launching anything;
    // retaining this distinction avoids labelling every HTTP409 uncertain.
    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (
            409,
            json!({"error":{
                "code":"main_session_mismatch",
                "message":"The main session already exists with different settings."
            }}),
        ),
    ]);
    let result = tool_result(execute(
        parse_action("send_familiar_message", args).unwrap(),
        &mut peer,
    ));
    assert_eq!(result["structuredContent"]["state"], "rejected");
    assert_eq!(
        result["structuredContent"]["error"]["code"],
        "main_session_mismatch"
    );
    assert_eq!(
        peer.calls
            .iter()
            .filter(|(method, _, _)| *method == "POST")
            .count(),
        1
    );
}

#[test]
fn accepted_send_reports_pending_and_checks_the_returned_binding() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let main = json!({"scopeKey":"familiar:nova:main","familiarId":"nova","currentSessionId":"s-1","conversationId":"c-1","harness":"codex","projectRoot":root});
    let mut accepted_session = session();
    accepted_session["harness"] = json!("codex");
    accepted_session["project_root"] = json!(root);
    accepted_session["conversation_id"] = json!("c-1");
    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (
            201,
            json!({"mode":"launched","session":accepted_session,"mainSession":main}),
        ),
    ]);
    let args = json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":project.path()});
    let action = parse_action("send_familiar_message", args.clone()).unwrap();
    let result = tool_result(execute(action, &mut peer));
    assert_eq!(result["structuredContent"]["state"], "accepted");
    assert_eq!(result["structuredContent"]["reply_state"], "pending");
    assert_eq!(
        result["structuredContent"]["revision_binding"],
        "unverified"
    );
    assert_eq!(
        peer.calls[1].2.as_ref().unwrap()["scope"],
        "familiar:nova:main"
    );
    assert!(peer.calls[1]
        .2
        .as_ref()
        .unwrap()
        .get("launchPolicy")
        .is_none());

    let mut peer = FakePeer::new(vec![
        (200, roster()),
        (
            201,
            json!({"mode":"launched","session":session(),"mainSession":{"familiarId":"kitty"}}),
        ),
    ]);
    let error = execute(
        parse_action("send_familiar_message", args).unwrap(),
        &mut peer,
    )
    .unwrap_err();
    assert_eq!(error.state, "delivery_unknown");
}

#[test]
fn oversized_tool_output_refuses_without_returning_an_advanced_cursor() {
    let result = tool_result(Ok(
        json!({"events":["x".repeat(MAX_PAYLOAD_BYTES)],"next_cursor":{"afterSeq":42}}),
    ));
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["structuredContent"]["error"]["code"],
        "response_too_large"
    );
    assert!(result["structuredContent"].get("next_cursor").is_none());
}

#[test]
fn oversized_accepted_send_preserves_a_small_receipt_and_never_becomes_rejected() {
    let result = tool_result(Ok(json!({
        "state":"accepted","delivery":"accepted","reply_state":"pending",
        "familiar_id":"nova","scope":"familiar:nova:main","session_id":"s-1","mode":"launched",
        "session":{"title":"x".repeat(MAX_PAYLOAD_BYTES)}
    })));
    assert_eq!(result["isError"], false);
    let receipt = &result["structuredContent"];
    assert_eq!(receipt["state"], "accepted");
    assert_eq!(receipt["delivery"], "accepted");
    assert_eq!(receipt["reply_state"], "pending");
    assert_eq!(receipt["session_id"], "s-1");
    assert_eq!(receipt["response_compacted"], true);
    assert!(receipt.get("session").is_none());
    assert!(serde_json::to_vec(&result).unwrap().len() < 2048);
}

#[test]
fn malformed_send_session_evidence_is_unknown_even_when_the_main_pointer_matches() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().canonicalize().unwrap();
    let main = json!({"scopeKey":"familiar:nova:main","familiarId":"nova","currentSessionId":"s-1","conversationId":"c-1","harness":"codex","projectRoot":root});
    let args = json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":project.path()});
    for (key, wrong) in [
        ("harness", json!("claude")),
        ("project_root", json!("/unrelated")),
        ("conversation_id", json!("c-other")),
    ] {
        let mut returned_session = session();
        returned_session["harness"] = json!("codex");
        returned_session["project_root"] = json!(root);
        returned_session["conversation_id"] = json!("c-1");
        returned_session[key] = wrong;
        let mut peer = FakePeer::new(vec![
            (200, roster()),
            (
                201,
                json!({"mode":"launched","session":returned_session,"mainSession":main}),
            ),
        ]);
        let error = execute(
            parse_action("send_familiar_message", args.clone()).unwrap(),
            &mut peer,
        )
        .unwrap_err();
        assert_eq!(error.state, "delivery_unknown");
        assert_eq!(
            peer.calls
                .iter()
                .filter(|(method, _, _)| *method == "POST")
                .count(),
            1
        );
    }
}

#[test]
fn daemon_replacement_and_missing_post_responses_never_trigger_replay() {
    let project = tempfile::tempdir().unwrap();
    let args = json!({"familiar_id":"nova","message":"hello","harness":"codex","project_root":project.path()});
    for (failure, state) in [
        (ClientError::DaemonInstanceChanged, "unavailable"),
        (
            ClientError::InvalidHttpResponse(coven_client::EMPTY_RESPONSE_TIMEOUT_MESSAGE.into()),
            "delivery_unknown",
        ),
        (
            ClientError::Io {
                operation: "failed to read Coven daemon response",
                source: std::io::ErrorKind::ConnectionReset.into(),
            },
            "delivery_unknown",
        ),
    ] {
        let mut peer = FakePeer::new(vec![(200, roster())]);
        peer.responses.push_back(Err(failure));
        let action = parse_action("send_familiar_message", args.clone()).unwrap();
        let result = tool_result(execute(action, &mut peer));
        let payload = &result["structuredContent"];
        assert_eq!(result["isError"], true);
        assert_eq!(payload["state"], state);
        if state == "delivery_unknown" {
            assert_eq!(payload["retry_safe"], false);
        }
        assert_eq!(
            peer.calls
                .iter()
                .filter(|(method, _, _)| *method == "POST")
                .count(),
            1
        );
    }
}
