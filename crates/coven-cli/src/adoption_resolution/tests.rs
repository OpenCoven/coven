use super::*;
use serde_json::{json, Value};

const AUTHORITY: &str = "11111111-1111-4111-8111-111111111111";

fn binding() -> Value {
    json!({
        "contract": "psyche.execution_binding.v1", "principalRef": "Principal:MixedCase",
        "familiarId": "familiar-1", "familiarSnapshotDigest": format!("sha256:{}", "a".repeat(64)),
        "projectDigest": format!("sha256:{}", "b".repeat(64)), "graphId": "graph-1",
        "nodeId": "node-1", "attemptId": "attempt-1", "requestDigest": format!("sha256:{}", "c".repeat(64)),
        "policyRevision": "policy:1", "expiresAt": "2000-01-01T00:00:00Z", "parent": null,
        "delegationDigest": null
    })
}

fn resolution() -> Value {
    json!({"contract": CONTRACT, "expectedAuthorityId": AUTHORITY, "operation": "launch",
    "sessionId": null, "executionBinding": binding(), "requestAdoption": {
        "contract": "psyche.request_adoption.v1", "key": "original:request",
        "requestDigest": binding()["requestDigest"]
    }})
}

fn query() -> Value {
    json!({"contract": CONTRACT, "expectedAuthorityId": AUTHORITY,
        "selector": {"principalRef": "Principal:MixedCase", "projectDigest": binding()["projectDigest"],
            "graphId": "graph-1", "parentSessionId": null}, "limit": 100, "cursor": null})
}

fn query_request(conn: &rusqlite::Connection) -> QueryRequest {
    let mut value = query();
    value["expectedAuthorityId"] = json!(store::read_authority(conn).unwrap().id);
    parse_query_body(&value.to_string()).unwrap()
}

fn query_fence(conn: &rusqlite::Connection, number: usize) -> anyhow::Result<ResolutionRequest> {
    let mut request = schema_request(conn);
    request.request_adoption.key = format!("query-key-{number}");
    request.execution_binding.attempt_id = format!("query-attempt-{number}");
    schema_fence(conn, &request)?;
    Ok(request)
}

#[test]
fn o4_query_partitions_principal_project_graph_and_parent() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let root = query_fence(&conn, 0)?;
    for (number, field) in ["principalRef", "projectDigest", "graphId", "parent"]
        .iter()
        .enumerate()
    {
        let mut value = resolution();
        value["expectedAuthorityId"] = json!(root.expected_authority_id);
        value["requestAdoption"]["key"] = json!(format!("partition-{number}"));
        value["executionBinding"]["attemptId"] = json!(format!("partition-{number}"));
        value["executionBinding"][*field] = match *field {
            "projectDigest" => json!(format!("sha256:{}", "d".repeat(64))),
            "parent" => {
                json!({"sessionId":AUTHORITY,"graphId":"parent","nodeId":"node","attemptId":"attempt"})
            }
            _ => json!("other"),
        };
        if *field == "parent" {
            value["executionBinding"]["delegationDigest"] = binding()["projectDigest"].clone();
        }
        schema_fence(&conn, &parse_resolution_body(&value.to_string())?)?;
    }
    let mut request = query_request(&conn);
    let page = store::query(&conn, &request)?;
    assert_eq!(page.items.len(), 2); // null parent selects root and child
    assert_eq!(page.items[0].execution_binding, root.execution_binding);
    assert!(page
        .items
        .iter()
        .all(|item| item.disposition == Disposition::ProvenNotAdopted));
    request.selector.parent_session_id = Some(AUTHORITY.to_owned());
    let page = store::query(&conn, &request)?;
    assert_eq!(page.items.len(), 1);
    assert!(page.items[0].execution_binding.parent.is_some());
    request.selector.parent_session_id = Some("22222222-2222-4222-8222-222222222222".to_owned());
    assert!(store::query(&conn, &request)?.items.is_empty());
    Ok(())
}

#[test]
fn o4_query_pages_append_only_high_water() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    for number in 0..5 {
        query_fence(&conn, number)?;
    }
    let mut request = query_request(&conn);
    request.limit = 2;
    let first = store::query(&conn, &request)?;
    assert_eq!(first.items.len(), 2);
    request.cursor = first.next_cursor;
    assert!(request.cursor.is_some());
    query_fence(&conn, 5)?;
    drop(conn);
    let conn = crate::store::open_store(&path)?;
    let second = store::query(&conn, &request)?;
    assert_eq!(second.items.len(), 2);
    request.cursor = second.next_cursor;
    let third = store::query(&conn, &request)?;
    assert_eq!(third.items.len(), 1);
    assert!(third.next_cursor.is_none());
    let keys: Vec<_> = first
        .items
        .into_iter()
        .chain(second.items)
        .chain(third.items)
        .map(|item| item.request_adoption.unwrap().key)
        .collect();
    assert_eq!(
        keys,
        (0..5).map(|n| format!("query-key-{n}")).collect::<Vec<_>>()
    );
    request.cursor = None;
    request.limit = 100;
    assert_eq!(store::query(&conn, &request)?.items.len(), 6);
    let before = home_files(temp.path())?;
    let changes = conn.total_changes();
    assert_eq!(store::query_home(temp.path(), &request)?.items.len(), 6);
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(home_files(temp.path())?, before);
    Ok(())
}

#[test]
fn o4_query_rejects_modified_cross_selector_and_cross_authority_cursor() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let state = store::read_authority(&conn)?;
    let request = query_request(&conn);
    let cursor = super::cursor::encode_cursor(&state, &request.selector, 10, 2)?;
    assert_eq!(
        super::cursor::decode_cursor(&state, &request.selector, &cursor)?,
        (10, 2)
    );
    assert_ne!(
        cursor,
        super::cursor::encode_cursor(&state, &request.selector, 10, 2)?
    );
    let invalid = |encoded: &str| {
        assert_eq!(
            super::cursor::decode_cursor(&state, &request.selector, encoded),
            Err(ResolutionError::Invalid("cursor"))
        )
    };
    for bad in [
        "".to_owned(),
        "A".repeat(2049),
        format!("{cursor}="),
        format!("!{}", &cursor[1..]),
    ] {
        invalid(&bad);
    }
    let mut modified = cursor.as_bytes().to_vec();
    modified[20] = if modified[20] == b'A' { b'B' } else { b'A' };
    invalid(std::str::from_utf8(&modified)?);
    for field in 0..4 {
        let mut selector = request.selector.clone();
        match field {
            0 => selector.principal_ref.push('x'),
            1 => selector.project_digest = format!("sha256:{}", "d".repeat(64)),
            2 => selector.graph_id.push('x'),
            _ => selector.parent_session_id = Some(AUTHORITY.to_owned()),
        }
        assert_eq!(
            super::cursor::decode_cursor(&state, &selector, &cursor),
            Err(ResolutionError::Invalid("cursor"))
        );
    }
    let mut other = state.clone();
    other.id = AUTHORITY.to_owned();
    assert_eq!(
        super::cursor::decode_cursor(&other, &request.selector, &cursor),
        Err(ResolutionError::Invalid("cursor"))
    );
    other = state.clone();
    other.cursor_key = [0; 32];
    assert_eq!(
        super::cursor::decode_cursor(&other, &request.selector, &cursor),
        Err(ResolutionError::Invalid("cursor"))
    );
    for (high, after) in [(-1, 1), (1, -1), (1, 0), (1, 2)] {
        assert_eq!(
            super::cursor::encode_cursor(&state, &request.selector, high, after),
            Err(ResolutionError::Invalid("cursor"))
        );
    }
    Ok(())
}

#[test]
fn o4_query_historical_reservations_remain_unknown() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    let b = &request.execution_binding;
    insert_historical_reservation(&conn, b)?;
    let page = store::query(&conn, &query_request(&conn))?;
    assert_eq!(page.items.len(), 1);
    let item = &page.items[0];
    assert_eq!(item.execution_binding, *b);
    assert!(item.request_adoption.is_none());
    assert_eq!(item.disposition, Disposition::Unknown);
    assert!(item.adoption.is_none() && item.fence.is_none());
    Ok(())
}

fn query_adoption(conn: &rusqlite::Connection, number: usize) -> anyhow::Result<String> {
    let mut request = schema_request(conn);
    request.request_adoption.key = format!("query-adopted-{number}");
    request.execution_binding.attempt_id = format!("query-adopted-{number}");
    let id = uuid::Uuid::new_v4().to_string();
    crate::store::durable_transaction(conn, || {
        conn.execute("INSERT INTO sessions (id,project_root,harness,title,status,created_at,updated_at,execution_binding_json) VALUES (?1,'/synthetic','codex','synthetic','created',?2,?2,?3)", rusqlite::params![id,"2026-11-03T00:00:00Z",serde_json::to_string(&request.execution_binding)?])?;
        crate::store::insert_launch_adoption(
            conn,
            &format!("query-record-{number}"),
            &id,
            &request.request_adoption,
            &request.execution_binding,
            "2026-11-03T00:00:00Z",
        )?;
        Ok(())
    })?;
    Ok(id)
}

#[test]
fn o4_query_observes_page_status_and_never_discovers_inputs() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let first_id = query_adoption(&conn, 0)?;
    let second_id = query_adoption(&conn, 1)?;
    let mut request = query_request(&conn);
    request.limit = 1;
    let first = store::query(&conn, &request)?;
    assert_eq!(
        first.items[0].adoption.as_ref().unwrap().session_status,
        "created"
    );
    conn.execute(
        "UPDATE sessions SET status='orphaned' WHERE id=?1",
        [&second_id],
    )?;
    request.cursor = first.next_cursor;
    let second = store::query(&conn, &request)?;
    assert_eq!(
        second.items[0].adoption.as_ref().unwrap().session_status,
        "orphaned"
    );
    assert!(second.next_cursor.is_none());
    let record = crate::store::load_request_adoption_by_id(&conn, "query-record-0")?.unwrap();
    let binding =
        crate::execution_binding::parse(&serde_json::from_str(&record.execution_binding_json)?)?;
    crate::store::insert_input_adoption(
        &conn,
        "query-input",
        &first_id,
        &crate::request_adoption::RequestAdoption {
            contract: crate::request_adoption::CONTRACT.to_owned(),
            key: "query-input-key".to_owned(),
            request_digest: binding.request_digest.clone(),
        },
        &binding,
        "2026-11-03T00:00:00Z",
    )?;
    request.limit = 100;
    request.cursor = None;
    assert_eq!(store::query(&conn, &request)?.items.len(), 2);
    conn.execute(
        "UPDATE sessions SET status='hidden-sentinel-status' WHERE id=?1",
        [&second_id],
    )?;
    assert_eq!(store::query(&conn, &request), Err(ResolutionError::Store));
    Ok(())
}

#[test]
fn o4_query_missing_or_corrupt_index_is_error_not_empty_discovery() -> anyhow::Result<()> {
    for corrupt in [false, true] {
        let temp = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
        query_fence(&conn, 0)?;
        if corrupt {
            conn.execute_batch("DROP TRIGGER o4_entries_no_update; UPDATE adoption_resolution_entries SET principal_ref='hidden-sentinel-principal'")?;
        } else {
            conn.execute_batch(
                "DROP TRIGGER o4_entries_no_delete; DELETE FROM adoption_resolution_entries",
            )?;
        }
        assert_eq!(
            store::query(&conn, &query_request(&conn)),
            Err(ResolutionError::Store)
        );
    }
    Ok(())
}

#[test]
fn o4_query_route_returns_only_closed_discovery_page_and_static_denials() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    query_fence(&conn, 0)?;
    let runtime = RouteRuntime::ready(&conn);
    let mut value = query();
    value["expectedAuthorityId"] = json!(store::read_authority(&conn)?.id);
    let response = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/query",
        &value.to_string(),
        &runtime,
    )?;
    assert_eq!(response.status, 200);
    let body: Value = serde_json::from_str(&response.body)?;
    assert_eq!(body.as_object().unwrap().len(), 2);
    let page = &body["data"];
    assert_eq!(page.as_object().unwrap().len(), 4);
    assert_eq!(page["items"][0].as_object().unwrap().len(), 5);
    assert_eq!(page["items"][0]["disposition"], "proven-not-adopted");
    value["cursor"] = json!("hidden-sentinel-cursor");
    let response = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/query",
        &value.to_string(),
        &runtime,
    )?;
    assert_eq!(response.status, 400);
    assert!(!response.body.contains("hidden-sentinel"));
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["details"],
        json!({"fields":["cursor"]})
    );
    Ok(())
}

fn closed_members(value: &Value, path: &[&str], query_request: bool) {
    let mut object = value;
    for key in path {
        object = &object[*key];
    }
    for key in object.as_object().unwrap().keys() {
        let mut missing = value.clone();
        let mut target = &mut missing;
        for component in path {
            target = &mut target[*component];
        }
        target.as_object_mut().unwrap().remove(key);
        let raw = missing.to_string();
        assert!(
            if query_request {
                parse_query_body(&raw).is_err()
            } else {
                parse_resolution_body(&raw).is_err()
            },
            "missing {path:?}/{key}"
        );
    }
    let mut extra = value.clone();
    let mut target = &mut extra;
    for component in path {
        target = &mut target[*component];
    }
    target["unexpected"] = json!("hidden-sentinel");
    assert!(if query_request {
        parse_query_body(&extra.to_string()).is_err()
    } else {
        parse_resolution_body(&extra.to_string()).is_err()
    });
    let object_raw = object.to_string();
    for (key, member) in object.as_object().unwrap() {
        let duplicate = format!(
            "{{{}:{},{}",
            serde_json::to_string(key).unwrap(),
            member,
            &object_raw[1..]
        );
        let raw = value.to_string().replacen(&object_raw, &duplicate, 1);
        assert!(
            if query_request {
                parse_query_body(&raw).is_err()
            } else {
                parse_resolution_body(&raw).is_err()
            },
            "duplicate {path:?}/{key}"
        );
    }
}

#[test]
fn o4_wire_rejects_every_missing_unknown_and_duplicate_member() {
    for path in [vec![], vec!["executionBinding"], vec!["requestAdoption"]] {
        closed_members(&resolution(), &path, false);
    }
    let mut child = resolution();
    child["executionBinding"]["parent"] = json!({"sessionId": AUTHORITY, "graphId": "parent-graph", "nodeId": "parent-node", "attemptId": "parent-attempt"});
    child["executionBinding"]["delegationDigest"] = binding()["projectDigest"].clone();
    assert!(parse_resolution_body(&child.to_string()).is_ok());
    closed_members(&child, &["executionBinding", "parent"], false);
    closed_members(&query(), &[], true);
    closed_members(&query(), &["selector"], true);
}

#[test]
fn o4_wire_preserves_o2_o3_bytes_and_expired_historical_proof() {
    let parsed = parse_resolution_body(&resolution().to_string()).unwrap();
    assert_eq!(
        serde_json::to_value(&parsed.execution_binding).unwrap(),
        binding()
    );
    assert_eq!(parsed.request_adoption.key, "original:request");
    assert_eq!(parsed.session_id, None);
    assert_eq!(parsed.execution_binding.expires_at, "2000-01-01T00:00:00Z");
}

#[test]
fn o4_wire_rejects_bad_operation_target_and_query_limits() {
    for (field, invalid) in [
        ("operation", json!("Launch")),
        ("operation", json!(null)),
        ("sessionId", json!(AUTHORITY)),
        ("expectedAuthorityId", json!("not-a-uuid")),
    ] {
        let mut value = resolution();
        value[field] = invalid;
        assert!(parse_resolution_body(&value.to_string()).is_err());
    }
    let mut input = resolution();
    input["operation"] = json!("input");
    assert!(parse_resolution_body(&input.to_string()).is_err());
    input["sessionId"] = json!(AUTHORITY);
    assert!(parse_resolution_body(&input.to_string()).is_ok());
    for limit in [
        json!(0),
        json!(101),
        json!(-1),
        json!(1.5),
        json!("1"),
        json!(null),
    ] {
        let mut value = query();
        value["limit"] = limit;
        assert_eq!(
            parse_query_body(&value.to_string()),
            Err(ResolutionError::Invalid("limit"))
        );
    }
    for limit in [1, 100] {
        let mut value = query();
        value["limit"] = json!(limit);
        assert!(parse_query_body(&value.to_string()).is_ok());
    }
}

#[test]
fn o4_wire_rejects_invalid_json_and_duplicate_members_at_arbitrary_depth() {
    for raw in [
        "",
        "{",
        "null",
        "[]",
        "true",
        "42",
        "{} {}",
        "{\"x\":1,\"x\":2}",
        "{\"items\":[{\"x\":1,\"x\":2}]}",
        "{\"x\":0,\"\\u0078\":1}",
    ] {
        assert!(
            parse_resolution_body(raw).is_err(),
            "invalid resolution {raw}"
        );
        assert!(parse_query_body(raw).is_err(), "invalid query {raw}");
    }
    assert_eq!(
        parse_unique_value(r#"{"array":[true,false,null,1,-1,1.5,"text"]}"#).unwrap(),
        json!({"array":[true,false,null,1,-1,1.5,"text"]})
    );
    let oversized = " ".repeat(crate::daemon::MAX_SOCKET_BODY_BYTES + 1);
    assert_eq!(
        parse_unique_value(&oversized),
        Err(ResolutionError::Invalid("body"))
    );
    let deeply_nested = format!("{}0{}", "[".repeat(200), "]".repeat(200));
    assert_eq!(
        parse_unique_value(&deeply_nested),
        Err(ResolutionError::Invalid("body"))
    );
}

#[test]
fn o4_wire_validates_nested_syntax_without_normalization() {
    for key in [
        "",
        &"x".repeat(256),
        "white space",
        "snowman-☃",
        "line\nbreak",
    ] {
        let mut value = resolution();
        value["requestAdoption"]["key"] = json!(key);
        assert_eq!(
            parse_resolution_body(&value.to_string()),
            Err(ResolutionError::Invalid("requestAdoption.key"))
        );
    }
    for key in ["x".to_string(), "x".repeat(255), "Az09._:/-".to_string()] {
        let mut value = resolution();
        value["requestAdoption"]["key"] = json!(key);
        assert_eq!(
            parse_resolution_body(&value.to_string())
                .unwrap()
                .request_adoption
                .key,
            key
        );
    }
    for invalid in [
        format!("sha256:{}", "A".repeat(64)),
        format!("sha512:{}", "a".repeat(64)),
        "sha256:abc".to_string(),
    ] {
        let mut value = resolution();
        value["requestAdoption"]["requestDigest"] = json!(invalid);
        assert!(parse_resolution_body(&value.to_string()).is_err());
        let mut value = query();
        value["selector"]["projectDigest"] = json!(invalid);
        assert_eq!(
            parse_query_body(&value.to_string()),
            Err(ResolutionError::Invalid("selector.projectDigest"))
        );
    }
    let mut value = resolution();
    value["requestAdoption"]["requestDigest"] = binding()["projectDigest"].clone();
    assert_eq!(
        parse_resolution_body(&value.to_string()),
        Err(ResolutionError::Invalid("requestAdoption.requestDigest"))
    );
    value["operation"] = json!("input");
    value["sessionId"] = json!(AUTHORITY);
    assert!(
        parse_resolution_body(&value.to_string()).is_ok(),
        "input digest is independent of launch digest"
    );
    for field in ["parent", "delegationDigest"] {
        let mut value = resolution();
        value["executionBinding"][field] = json!("invalid");
        assert!(parse_resolution_body(&value.to_string()).is_err());
    }
    for field in ["principalRef", "graphId"] {
        for invalid in ["", "has space", "☃"] {
            let mut value = query();
            value["selector"][field] = json!(invalid);
            assert!(parse_query_body(&value.to_string()).is_err());
        }
    }
}

#[test]
fn o4_wire_requires_canonical_uuids_and_exact_contracts() {
    for invalid in [
        "AAAAAAAA-AAAA-4AAA-8AAA-AAAAAAAAAAAA",
        "11111111111141118111111111111111",
        "urn:uuid:11111111-1111-4111-8111-111111111111",
        "hidden-session",
    ] {
        let mut value = resolution();
        value["expectedAuthorityId"] = json!(invalid);
        assert_eq!(
            parse_resolution_body(&value.to_string()),
            Err(ResolutionError::Invalid("expectedAuthorityId"))
        );
        let mut value = query();
        value["selector"]["parentSessionId"] = json!(invalid);
        assert_eq!(
            parse_query_body(&value.to_string()),
            Err(ResolutionError::Invalid("selector.parentSessionId"))
        );
    }
    for (path, expected) in [
        (vec!["contract"], "contract"),
        (
            vec!["executionBinding", "contract"],
            "executionBinding.contract",
        ),
        (
            vec!["requestAdoption", "contract"],
            "requestAdoption.contract",
        ),
    ] {
        let mut value = resolution();
        let mut target = &mut value;
        for field in path {
            target = &mut target[field];
        }
        *target = json!("unsupported-sentinel");
        assert_eq!(
            parse_resolution_body(&value.to_string()),
            Err(ResolutionError::Unsupported(expected))
        );
    }
}

#[test]
fn o4_wire_denials_have_static_redacted_status_code_message_and_details() {
    let cases = [
        (
            ResolutionError::Invalid("body"),
            400,
            "adoption_resolution_invalid",
            "Adoption resolution request is invalid.",
            json!({"fields":["body"]}),
        ),
        (
            ResolutionError::Unsupported("contract"),
            400,
            "adoption_resolution_unsupported",
            "Adoption resolution contract is unsupported.",
            json!({"fields":["contract"]}),
        ),
        (
            ResolutionError::Forbidden,
            403,
            "forbidden",
            "Adoption resolution is not permitted.",
            Value::Null,
        ),
        (
            ResolutionError::Conflict("requestAdoption.key"),
            409,
            "adoption_resolution_conflict",
            "Adoption resolution identity conflicts with retained evidence.",
            json!({"fields":["requestAdoption.key"]}),
        ),
        (
            ResolutionError::Fenced,
            409,
            "request_adoption_fenced",
            "Request admission is durably fenced.",
            Value::Null,
        ),
        (
            ResolutionError::Unknown,
            409,
            "adoption_resolution_unknown",
            "Adoption resolution remains unresolved.",
            Value::Null,
        ),
        (
            ResolutionError::AuthorityLost,
            409,
            "adoption_resolution_authority_lost",
            "Adoption resolution authority continuity is unavailable.",
            Value::Null,
        ),
        (
            ResolutionError::Busy,
            503,
            "adoption_resolution_busy",
            "Adoption resolution is temporarily unavailable.",
            Value::Null,
        ),
        (
            ResolutionError::Store,
            500,
            "adoption_resolution_store_error",
            "Adoption resolution evidence could not be read or committed.",
            Value::Null,
        ),
    ];
    for (error, status, code, message, details) in cases {
        assert_eq!(error.status(), status);
        assert_eq!(error.code(), code);
        assert_eq!(error.message(), message);
        assert_eq!(error.details(), details);
        assert_eq!(error.to_string(), message);
        assert!(std::error::Error::source(&error).is_none());
    }
    for field in ["sessionId", "expectedAuthorityId", "operation"] {
        let mut value = resolution();
        value[field] = json!("private-payload-path-cursor-digest-binding-sentinel");
        let error = parse_resolution_body(&value.to_string()).unwrap_err();
        assert!(!format!("{error:?} {error:#} {}", error.details()).contains("sentinel"));
    }
}

#[test]
fn o4_wire_serializes_exact_response_shapes_deterministically() {
    let unknown = ResolutionData {
        contract: CONTRACT,
        authority_id: AUTHORITY.to_owned(),
        disposition: Disposition::Unknown,
        adoption: None,
        fence: None,
    };
    assert_eq!(
        serde_json::to_value(&unknown).unwrap(),
        json!({"contract": CONTRACT, "authorityId": AUTHORITY, "disposition": "unknown", "adoption": null, "fence": null})
    );
    let fence = FenceEvidence {
        id: AUTHORITY.to_owned(),
        committed_at: "2026-11-03T00:00:00Z".to_owned(),
        scope: FenceScope::RequestAndAttempt,
    };
    let fenced = ResolutionData {
        disposition: Disposition::ProvenNotAdopted,
        fence: Some(fence),
        ..unknown.clone()
    };
    assert_eq!(
        serde_json::to_value(&fenced).unwrap()["fence"]["scope"],
        json!("request-and-attempt")
    );
    assert_eq!(
        serde_json::to_value(FenceScope::Request).unwrap(),
        json!("request")
    );
    let adoption = AdoptionEvidence {
        operation: "launch",
        session_id: AUTHORITY.to_owned(),
        adopted_at: "2026-11-03T00:00:00Z".to_owned(),
        session_status: "created".to_owned(),
        delivery: "not_asserted",
    };
    let adopted = ResolutionData {
        disposition: Disposition::Adopted,
        adoption: Some(adoption),
        ..unknown
    };
    assert_eq!(
        serde_json::to_value(&adopted).unwrap()["adoption"],
        json!({"operation":"launch", "sessionId":AUTHORITY, "adoptedAt":"2026-11-03T00:00:00Z", "sessionStatus":"created", "delivery":"not_asserted"})
    );
    assert_eq!(
        serde_json::to_string(&adopted).unwrap(),
        serde_json::to_string(&adopted.clone()).unwrap()
    );
}

#[test]
fn o4_wire_preserves_arbitrary_precision_numbers_without_object_spoofing() {
    for raw in [
        "1.5",
        "18446744073709551616",
        "-18446744073709551616",
        "1e300",
    ] {
        assert_eq!(
            parse_unique_value(raw).unwrap(),
            serde_json::from_str::<Value>(raw).unwrap()
        );
    }
    let raw = r#"{"$serde_json::private::Number":"1.5"}"#;
    let parsed = parse_unique_value(raw).unwrap();
    assert!(parsed.is_object());
    assert_eq!(parsed["$serde_json::private::Number"], json!("1.5"));
    let mut value = query();
    value["limit"] = parsed;
    assert_eq!(
        parse_query_body(&value.to_string()),
        Err(ResolutionError::Invalid("limit"))
    );
}

fn schema_request(conn: &rusqlite::Connection) -> ResolutionRequest {
    let mut value = resolution();
    value["expectedAuthorityId"] = json!(store::read_authority(conn).unwrap().id);
    parse_resolution_body(&value.to_string()).unwrap()
}

fn insert_schema_session(
    conn: &rusqlite::Connection,
    request: &ResolutionRequest,
) -> anyhow::Result<()> {
    conn.execute("INSERT INTO sessions (id,project_root,harness,title,status,created_at,updated_at,execution_binding_json) VALUES (?1,'/synthetic','codex','synthetic','created',?2,?2,?3)", rusqlite::params![AUTHORITY, "2026-11-03T00:00:00Z", serde_json::to_string(&request.execution_binding)?])?;
    Ok(())
}

fn schema_fence(
    conn: &rusqlite::Connection,
    request: &ResolutionRequest,
) -> anyhow::Result<ResolutionData> {
    crate::store::durable_transaction(conn, || {
        Ok(store::commit_absent_fence(
            conn,
            request,
            "2026-11-03T00:00:00Z",
        )?)
    })
}

#[test]
fn o4_schema_is_atomic_and_reopen_preserves_authority() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let state = store::read_authority(&conn)?;
    assert!(canonical_uuid(&state.id));
    assert_eq!(state.cursor_key.len(), 32);
    assert!(state.cursor_key.iter().any(|byte| *byte != 0));
    drop(conn);
    let conn = crate::store::open_initialized_store(&path)?;
    let reopened = store::read_authority(&conn)?;
    assert_eq!(reopened.id, state.id);
    assert_eq!(reopened.cursor_key, state.cursor_key);
    for table in [
        "adoption_resolution_authority",
        "adoption_exclusions",
        "adoption_resolution_entries",
    ] {
        for mutation in [
            format!("DELETE FROM {table}"),
            format!("UPDATE {table} SET rowid=rowid"),
        ] {
            // Authority has a row; create an exclusion/index row for the others.
            if table != "adoption_resolution_authority" {
                schema_fence(&conn, &schema_request(&conn))?;
            }
            assert!(
                conn.execute_batch(&mutation).is_err(),
                "append-only {table}"
            );
        }
    }
    Ok(())
}

#[test]
fn o4_schema_rolls_back_failed_initialization_and_refuses_partial_metadata() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    conn.execute_batch("DROP TABLE adoption_resolution_entries; DROP TABLE adoption_exclusions; DROP TABLE adoption_resolution_authority;")?;
    let failed: anyhow::Result<()> = crate::store::durable_transaction(&conn, || {
        store::initialize(&conn)?;
        anyhow::bail!("injected migration failure");
    });
    assert!(failed.is_err());
    let count: i64 = conn.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('adoption_resolution_authority','adoption_exclusions','adoption_resolution_entries')", [], |row| row.get(0))?;
    assert_eq!(count, 0, "all O4 schema work must roll back together");
    store::initialize(&conn)?;
    conn.execute_batch("DROP TABLE adoption_resolution_entries;")?;
    assert_eq!(store::initialize(&conn).err(), Some(ResolutionError::Store));
    Ok(())
}

#[test]
fn o4_schema_raw_writers_cannot_cross_adopted_and_excluded_identity() -> anyhow::Result<()> {
    for fence_first in [true, false] {
        let temp = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
        let request = schema_request(&conn);
        insert_schema_session(&conn, &request)?;
        if fence_first {
            let fence = schema_fence(&conn, &request)?;
            assert_eq!(fence.disposition, Disposition::ProvenNotAdopted);
            assert!(crate::store::insert_launch_adoption(
                &conn,
                "synthetic-adoption",
                AUTHORITY,
                &request.request_adoption,
                &request.execution_binding,
                "2026-11-03T00:00:00Z"
            )
            .is_err());
            let mut new_key = request.request_adoption.clone();
            new_key.key = "different:key".to_owned();
            assert!(
                crate::store::insert_launch_adoption(
                    &conn,
                    "synthetic-adoption",
                    AUTHORITY,
                    &new_key,
                    &request.execution_binding,
                    "2026-11-03T00:00:00Z"
                )
                .is_err(),
                "attempt exclusion survives a changed key"
            );
            assert_eq!(schema_fence(&conn, &request)?, fence);
        } else {
            crate::store::insert_launch_adoption(
                &conn,
                "synthetic-adoption",
                AUTHORITY,
                &request.request_adoption,
                &request.execution_binding,
                "2026-11-03T00:00:00Z",
            )?;
            let adopted = schema_fence(&conn, &request)?;
            assert_eq!(adopted.disposition, Disposition::Adopted);
            assert!(adopted.fence.is_none());
        }
        let exclusions: i64 =
            conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| {
                row.get(0)
            })?;
        let adoptions: i64 =
            conn.query_row("SELECT count(*) FROM request_adoptions", [], |row| {
                row.get(0)
            })?;
        assert_eq!(
            (adoptions, exclusions),
            if fence_first { (0, 1) } else { (1, 0) }
        );
        let entries: i64 = conn.query_row(
            "SELECT count(*) FROM adoption_resolution_entries",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(entries, 1);
    }
    Ok(())
}

#[test]
fn o4_schema_old_writer_without_marker_cannot_adopt() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    let old = rusqlite::Connection::open(&path)?;
    assert!(crate::store::insert_launch_adoption(
        &old,
        "synthetic-adoption",
        AUTHORITY,
        &request.request_adoption,
        &request.execution_binding,
        "2026-11-03T00:00:00Z"
    )
    .is_err());
    store::register_writer(&old)?;
    crate::store::insert_launch_adoption(
        &old,
        "synthetic-adoption",
        AUTHORITY,
        &request.request_adoption,
        &request.execution_binding,
        "2026-11-03T00:00:00Z",
    )?;
    Ok(())
}

#[test]
fn o4_schema_retention_survives_every_existing_lifecycle_operation() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let mut request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    request.operation = crate::store::RequestAdoptionOperation::Input;
    request.session_id = Some(AUTHORITY.to_owned());
    let fence = schema_fence(&conn, &request)?;
    crate::store::archive_session(&conn, AUTHORITY, "2026-11-03T00:00:00Z")?;
    crate::store::summon_session(&conn, AUTHORITY, "2026-11-03T00:00:00Z")?;
    conn.execute("DELETE FROM events", [])?;
    assert!(crate::store::sacrifice_session(&conn, AUTHORITY).is_err());
    drop(conn);
    let conn = crate::store::open_initialized_store(&path)?;
    assert_eq!(store::read_exact(&conn, &request)?, fence);
    Ok(())
}

#[test]
fn o4_schema_missing_write_guard_refuses_readiness() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    conn.execute_batch("DROP TRIGGER o4_exclusion_guard;")?;
    assert_eq!(store::initialize(&conn).err(), Some(ResolutionError::Store));
    Ok(())
}

#[test]
fn o4_schema_rejects_raw_exclusion_after_adoption_and_preserves_hidden_rowids() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    crate::store::insert_launch_adoption(
        &conn,
        "synthetic-adoption",
        AUTHORITY,
        &request.request_adoption,
        &request.execution_binding,
        "2026-11-03T00:00:00Z",
    )?;
    let b = &request.execution_binding;
    assert!(conn.execute("INSERT INTO adoption_exclusions(id,adoption_key,contract,operation,request_digest,execution_binding_json,principal_ref,project_digest,graph_id,node_id,attempt_id,committed_at) VALUES(?1,?2,?3,'launch',?4,?5,?6,?7,?8,?9,?10,'2026-11-03T00:00:00Z')",
        rusqlite::params![AUTHORITY, request.request_adoption.key, request.request_adoption.contract, request.request_adoption.request_digest, serde_json::to_string(b)?, b.principal_ref,b.project_digest,b.graph_id,b.node_id,b.attempt_id]).is_err());
    conn.execute_batch("PRAGMA recursive_triggers=OFF;")?;
    assert!(conn.execute_batch("INSERT OR REPLACE INTO adoption_resolution_entries(sequence,source_kind,source_id,principal_ref,project_digest,graph_id,parent_session_id) SELECT sequence,source_kind,source_id,principal_ref,project_digest,graph_id,parent_session_id FROM adoption_resolution_entries;").is_err(), "BEFORE INSERT must prevent rowid replacement even without recursive delete triggers");
    Ok(())
}

#[test]
fn o4_schema_reopen_retries_directory_sync_without_a_marker_write() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let state = store::read_authority(&conn)?;
    let changes = conn.total_changes();
    crate::durable_fs::fail_next_directory_sync();
    assert!(store::initialize(&conn).is_err());
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(store::initialize(&conn)?.id, state.id);
    assert_eq!(conn.total_changes(), changes);
    Ok(())
}

#[test]
fn o4_schema_retries_the_post_commit_directory_barrier() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let first: anyhow::Result<ResolutionData> = crate::store::durable_transaction(&conn, || {
        let result = store::commit_absent_fence(&conn, &request, "2026-11-03T00:00:00Z")?;
        crate::durable_fs::fail_next_directory_sync();
        Ok(result)
    });
    assert!(
        first.is_err(),
        "commit succeeds but the acknowledgement barrier fails"
    );
    let retained = store::read_exact(&conn, &request)?;
    assert_eq!(retained.disposition, Disposition::ProvenNotAdopted);
    crate::durable_fs::fail_next_directory_sync();
    assert!(
        schema_fence(&conn, &request).is_err(),
        "retry repeats the failed namespace barrier"
    );
    assert_eq!(schema_fence(&conn, &request)?, retained);
    Ok(())
}

#[test]
fn o4_schema_missing_retained_adoption_refuses_repair() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    crate::store::insert_launch_adoption(
        &conn,
        "synthetic-adoption",
        AUTHORITY,
        &request.request_adoption,
        &request.execution_binding,
        "2026-11-03T00:00:00Z",
    )?;
    // Deliberately corrupt the ledger, leaving the retained discovery source.
    conn.execute_batch("DROP TRIGGER request_adoptions_no_delete; DELETE FROM request_adoptions;")?;
    assert_eq!(store::initialize(&conn).err(), Some(ResolutionError::Store));
    drop(conn);
    assert!(
        crate::store::initialize_store(&path).is_err(),
        "startup cannot reconstruct lost O4 evidence"
    );
    Ok(())
}

fn home_files(home: &std::path::Path) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let mut names = std::fs::read_dir(home)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    Ok(names)
}

#[test]
fn o4_lookup_absent_request_is_unknown_and_creates_no_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let missing = temp.path().join("absent-home");
    let request = parse_resolution_body(&resolution().to_string())?;
    assert_eq!(
        store::lookup(&missing, &request),
        Err(ResolutionError::AuthorityLost)
    );
    assert!(!missing.exists());
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let before = home_files(temp.path())?;
    let changes: i64 = conn.pragma_query_value(None, "data_version", |row| row.get(0))?;
    let result = store::lookup(temp.path(), &request)?;
    assert_eq!(result.disposition, Disposition::Unknown);
    assert_eq!(result.adoption, None);
    assert_eq!(result.fence, None);
    assert_eq!(home_files(temp.path())?, before);
    assert_eq!(
        conn.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
        changes
    );
    Ok(())
}

#[test]
fn o4_lookup_authority_mismatch_creates_no_admission_locks() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let mut request = schema_request(&conn);
    request.expected_authority_id = AUTHORITY.to_owned();
    let before = home_files(temp.path())?;
    assert_eq!(
        store::lookup(temp.path(), &request),
        Err(ResolutionError::AuthorityLost)
    );
    assert_eq!(
        store::return_or_fence(
            temp.path(),
            &request,
            std::time::Instant::now() + std::time::Duration::from_secs(30)
        ),
        Err(ResolutionError::AuthorityLost)
    );
    assert_eq!(home_files(temp.path())?, before);
    Ok(())
}

#[test]
fn o4_fence_races_admission_in_both_orders() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};
    for adoption_first in [true, false] {
        let temp = tempfile::tempdir()?;
        let home = temp.path().to_path_buf();
        let conn = crate::store::open_store(&home.join("coven.sqlite3"))?;
        let request = schema_request(&conn);
        insert_schema_session(&conn, &request)?;
        if adoption_first {
            let b = &request.execution_binding;
            let scope = [
                b.principal_ref.as_str(),
                b.project_digest.as_str(),
                b.graph_id.as_str(),
                b.node_id.as_str(),
                b.attempt_id.as_str(),
            ];
            let gate = crate::adoption_gate::AdoptionGate::acquire(
                &home,
                &request.request_adoption.key,
                Some(&scope),
            )?;
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let worker_home = home.clone();
            let worker_request = request.clone();
            let worker = std::thread::spawn(move || {
                ready_tx.send(()).unwrap();
                store::return_or_fence(
                    &worker_home,
                    &worker_request,
                    Instant::now() + Duration::from_secs(30),
                )
            });
            ready_rx.recv()?;
            crate::store::durable_transaction(&conn, || {
                crate::store::insert_launch_adoption(
                    &conn,
                    "synthetic-adoption",
                    AUTHORITY,
                    &request.request_adoption,
                    b,
                    "2026-11-03T00:00:00Z",
                )
            })?;
            drop(gate);
            assert_eq!(worker.join().unwrap()?.disposition, Disposition::Adopted);
        } else {
            let fenced =
                store::return_or_fence(&home, &request, Instant::now() + Duration::from_secs(30))?;
            assert_eq!(fenced.disposition, Disposition::ProvenNotAdopted);
            assert!(crate::store::insert_launch_adoption(
                &conn,
                "synthetic-adoption",
                AUTHORITY,
                &request.request_adoption,
                &request.execution_binding,
                "2026-11-03T00:00:00Z"
            )
            .is_err());
        }
        assert_eq!(
            store::lookup(&home, &request)?.disposition,
            if adoption_first {
                Disposition::Adopted
            } else {
                Disposition::ProvenNotAdopted
            }
        );
    }
    Ok(())
}

#[test]
fn o4_fence_retry_after_lost_commit_reply_is_identical() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(30);
    crate::durable_fs::fail_next_directory_sync();
    assert_eq!(
        store::return_or_fence(temp.path(), &request, deadline()),
        Err(ResolutionError::Store)
    );
    let retained = store::lookup(temp.path(), &request)?;
    assert_eq!(retained.disposition, Disposition::ProvenNotAdopted);
    crate::durable_fs::fail_next_directory_sync();
    assert_eq!(
        store::return_or_fence(temp.path(), &request, deadline()),
        Err(ResolutionError::Store)
    );
    assert_eq!(
        store::return_or_fence(temp.path(), &request, deadline())?,
        retained
    );
    Ok(())
}

#[test]
fn o4_adopted_return_does_not_claim_runtime_containment() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    crate::store::insert_launch_adoption(
        &conn,
        "synthetic-adoption",
        AUTHORITY,
        &request.request_adoption,
        &request.execution_binding,
        "2026-11-03T00:00:00Z",
    )?;
    let result = store::return_or_fence(
        temp.path(),
        &request,
        std::time::Instant::now() + std::time::Duration::from_secs(30),
    )?;
    assert_eq!(result.disposition, Disposition::Adopted);
    assert_eq!(result.fence, None);
    let evidence = result.adoption.unwrap();
    assert_eq!(evidence.session_status, "created");
    assert_eq!(evidence.delivery, "not_asserted");
    assert_eq!(
        conn.query_row("SELECT count(*) FROM events", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn o4_fence_lock_deadline_is_busy_without_exclusion() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let _held = crate::adoption_gate::AdoptionGate::acquire(
        temp.path(),
        &request.request_adoption.key,
        None,
    )?;
    // An explicitly held lock is the injected slow path. No elapsed-time
    // assertion or scheduler-selected ordering is needed to prove its class.
    assert_eq!(
        store::return_or_fence(
            temp.path(),
            &request,
            std::time::Instant::now() + std::time::Duration::from_millis(25)
        ),
        Err(ResolutionError::Busy)
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn o4_schema_accepts_daemon_timestamp_precision_without_normalizing_receipts() -> anyhow::Result<()>
{
    for timestamp in [
        "2026-11-03T00:00:00Z",
        "2026-11-03T00:00:00.123Z",
        "2026-11-03T00:00:00.123000Z",
        "2026-11-03T00:00:00.123000000Z",
        "2026-11-03T00:00:00.000000000Z",
    ] {
        let temp = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
        let request = schema_request(&conn);
        let result = crate::store::durable_transaction(&conn, || {
            Ok(store::commit_absent_fence(&conn, &request, timestamp)?)
        })?;
        assert_eq!(result.fence.unwrap().committed_at, timestamp);
    }
    Ok(())
}

#[test]
fn o4_lookup_retained_receipt_repeats_barrier_without_logical_writes() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let fence = schema_fence(&conn, &request)?;
    let before = home_files(temp.path())?;
    let version: i64 = conn.pragma_query_value(None, "data_version", |row| row.get(0))?;
    crate::durable_fs::fail_next_directory_sync();
    assert_eq!(
        store::lookup(temp.path(), &request),
        Err(ResolutionError::Store),
        "an unconfirmed namespace barrier cannot acknowledge retained proof"
    );
    assert_eq!(store::lookup(temp.path(), &request)?, fence);
    assert_eq!(home_files(temp.path())?, before);
    assert_eq!(
        conn.pragma_query_value(None, "data_version", |row| row.get::<_, i64>(0))?,
        version
    );
    Ok(())
}

#[test]
fn o4_fence_input_excludes_only_exact_key_and_unknown_target_never_proves_absence(
) -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let mut request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    request.operation = crate::store::RequestAdoptionOperation::Input;
    request.session_id = Some(AUTHORITY.to_owned());
    let deadline = || std::time::Instant::now() + std::time::Duration::from_secs(30);
    let first = store::return_or_fence(temp.path(), &request, deadline())?;
    assert_eq!(first.fence.unwrap().scope, FenceScope::Request);
    let mut changed = request.clone();
    changed.request_adoption.request_digest = request.execution_binding.project_digest.clone();
    assert_eq!(
        store::return_or_fence(temp.path(), &changed, deadline()),
        Err(ResolutionError::Conflict("requestAdoption.key"))
    );
    changed = request.clone();
    changed.request_adoption.key = "distinct:future-input".to_owned();
    assert_eq!(
        store::lookup(temp.path(), &changed)?.disposition,
        Disposition::Unknown
    );
    assert_eq!(
        store::return_or_fence(temp.path(), &changed, deadline())?.disposition,
        Disposition::ProvenNotAdopted
    );
    let mut mismatch = request.clone();
    mismatch.execution_binding.node_id = "other-node".to_owned();
    assert_eq!(
        store::return_or_fence(temp.path(), &mismatch, deadline()),
        Err(ResolutionError::Conflict("requestAdoption.key"))
    );
    mismatch.request_adoption.key = "other:key".to_owned();
    let error = store::return_or_fence(temp.path(), &mismatch, deadline()).unwrap_err();
    assert_eq!(error.code(), "execution_binding_mismatch");
    assert_eq!(error.status(), 409);
    assert_eq!(
        error.details(),
        json!({"fields":["executionBinding.nodeId"]})
    );
    assert!(!error.message().contains("other-node"));
    changed.session_id = Some("22222222-2222-4222-8222-222222222222".to_owned());
    changed.request_adoption.key = "unavailable:target".to_owned();
    assert_eq!(
        store::return_or_fence(temp.path(), &changed, deadline()),
        Err(ResolutionError::Unknown)
    );
    conn.execute("INSERT INTO sessions (id,project_root,harness,title,status,created_at,updated_at) VALUES (?1,'/synthetic','codex','synthetic','created',?2,?2)", rusqlite::params![changed.session_id, "2026-11-03T00:00:00Z"])?;
    assert_eq!(
        store::return_or_fence(temp.path(), &changed, deadline()),
        Err(ResolutionError::Unknown)
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| row
            .get::<_, i64>(0))?,
        2
    );
    Ok(())
}

#[test]
fn o4_lookup_historical_reservation_cannot_fabricate_a_request_or_fence() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    insert_schema_session(&conn, &request)?;
    let b = &request.execution_binding;
    insert_historical_reservation(&conn, b)?;
    let before = home_files(temp.path())?;
    assert_eq!(
        store::lookup(temp.path(), &request),
        Err(ResolutionError::Unknown)
    );
    assert_eq!(
        store::return_or_fence(
            temp.path(),
            &request,
            std::time::Instant::now() + std::time::Duration::from_secs(30)
        ),
        Err(ResolutionError::Unknown)
    );
    assert_eq!(home_files(temp.path())?, before);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[test]
fn o4_fence_sqlite_writer_contention_is_busy_without_effects() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    conn.execute_batch("BEGIN IMMEDIATE;")?;
    let result = store::return_or_fence(
        temp.path(),
        &request,
        std::time::Instant::now() + std::time::Duration::from_millis(25),
    );
    conn.execute_batch("ROLLBACK;")?;
    assert_eq!(result, Err(ResolutionError::Busy));
    assert_eq!(
        conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn o4_lookup_read_only_home_creates_no_files_or_permission_changes() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let request = schema_request(&conn);
    let before = home_files(temp.path())?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))?;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o500))?;
    let result = store::lookup(temp.path(), &request);
    let actual_mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(result?.disposition, Disposition::Unknown);
    assert_eq!(actual_mode, 0o400);
    assert_eq!(home_files(temp.path())?, before);
    Ok(())
}

#[cfg(unix)]
#[test]
fn o4_lookup_never_hardens_permissions_as_a_read_side_effect() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let request = schema_request(&conn);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
    let result = store::lookup(temp.path(), &request);
    let actual_mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(result, Err(ResolutionError::Store));
    assert_eq!(actual_mode, 0o644);
    Ok(())
}

#[test]
fn o4_lookup_does_not_create_sqlite_sidecars_outside_ready_runtime() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    drop(conn);
    let before = home_files(temp.path())?;
    let result = store::lookup(temp.path(), &request);
    assert_eq!(
        home_files(temp.path())?,
        before,
        "recovery cannot initialize SQLite WAL or shared-memory files"
    );
    assert_eq!(
        result,
        Err(ResolutionError::Busy),
        "startup must prepare and retain the WAL reader state before readiness"
    );
    Ok(())
}

#[test]
fn o4_lookup_uri_preserves_reserved_path_characters() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    #[cfg(unix)]
    const NAME: &str = "space ? # %";
    #[cfg(not(unix))]
    const NAME: &str = "space # %";
    let home = temp.path().join(NAME);
    let conn = crate::store::open_store(&home.join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    assert_eq!(
        store::lookup(&home, &request)?.disposition,
        Disposition::Unknown
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn o4_lookup_refuses_final_store_symlink_without_hardening_its_target() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let target = temp.path().join("target.sqlite3");
    let conn = crate::store::open_store(&target)?;
    let request = schema_request(&conn);
    let home = temp.path().join("linked-home");
    std::fs::create_dir(&home)?;
    std::os::unix::fs::symlink(&target, home.join("coven.sqlite3"))?;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644))?;
    let result = store::lookup(&home, &request);
    let mode = std::fs::metadata(&target)?.permissions().mode() & 0o777;
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(result, Err(ResolutionError::Store));
    assert_eq!(mode, 0o644);
    Ok(())
}

#[derive(Default)]
struct RouteRuntime {
    launches: std::sync::atomic::AtomicUsize,
    inputs: std::sync::Mutex<Vec<Value>>,
    resolution: Option<ResolutionHealth>,
}
impl RouteRuntime {
    fn ready(conn: &rusqlite::Connection) -> Self {
        Self {
            resolution: Some(ResolutionHealth {
                authority_id: store::read_authority(conn).unwrap().id,
                contract: CONTRACT,
                retention: "indefinite",
            }),
            ..Self::default()
        }
    }
}
impl crate::api::SessionRuntime for RouteRuntime {
    fn adoption_resolution_health(&self) -> Option<ResolutionHealth> {
        self.resolution.clone()
    }
    fn launch_session(&self, _launch: &crate::api::SessionLaunch) -> anyhow::Result<()> {
        self.launches
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
    fn send_input(&self, _id: &str, payload: &Value) -> anyhow::Result<()> {
        self.inputs.lock().unwrap().push(payload.clone());
        Ok(())
    }
    fn kill_session(&self, _id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

fn o4_post(
    home: &std::path::Path,
    route: &str,
    raw: &str,
    runtime: &dyn crate::api::SessionRuntime,
) -> anyhow::Result<crate::api::ApiResponse> {
    crate::api::handle_request_with_runtime("POST", route, home, None, Some(raw), runtime)
}

fn o4_health(
    home: &std::path::Path,
    runtime: &dyn crate::api::SessionRuntime,
    authority: crate::request_authority::RequestAuthority,
) -> anyhow::Result<Value> {
    let response = crate::api::handle_request_with_runtime_and_authority(
        "GET",
        "/api/v1/health",
        home,
        None,
        None,
        runtime,
        authority,
    )?;
    assert_eq!(response.status, 200);
    Ok(serde_json::from_str(&response.body)?)
}

#[test]
fn o4_health_requires_ready_owner_runtime() -> anyhow::Result<()> {
    use crate::request_authority::RequestAuthority;
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let state = store::read_authority(&conn)?;
    let runtime =
        crate::daemon::LiveSessionRuntime::try_with_coven_home(temp.path().to_path_buf())?;
    let owner = o4_health(temp.path(), &runtime, RequestAuthority::OwnerLocalIpc)?;
    assert_eq!(owner["ok"], true);
    assert_eq!(owner["apiVersion"], "coven.daemon.v1");
    assert_eq!(
        owner["capabilities"]["adoptionResolutionContracts"],
        json!([CONTRACT])
    );
    assert_eq!(
        owner["capabilities"]["adoptionResolutionAuthorityId"],
        state.id
    );
    assert_eq!(
        owner["capabilities"]["adoptionResolutionRetention"],
        "indefinite"
    );
    for health in [
        o4_health(temp.path(), &runtime, RequestAuthority::Tcp)?,
        o4_health(
            temp.path(),
            &RouteRuntime::default(),
            RequestAuthority::OwnerLocalIpc,
        )?,
    ] {
        assert_eq!(
            health["capabilities"]["adoptionResolutionContracts"],
            json!([])
        );
        assert!(health["capabilities"]["adoptionResolutionAuthorityId"].is_null());
        assert!(health["capabilities"]["adoptionResolutionRetention"].is_null());
    }
    let request = schema_request(&conn);
    let response = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/lookup",
        &serde_json::to_string(&json!({
            "contract":CONTRACT,"expectedAuthorityId":request.expected_authority_id,"operation":"launch","sessionId":null,
            "executionBinding":request.execution_binding,"requestAdoption":request.request_adoption
        }))?,
        &RouteRuntime::default(),
    )?;
    assert_eq!(response.status, 409);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        "adoption_resolution_authority_lost"
    );
    Ok(())
}

#[test]
fn o4_health_creates_no_store_or_lock_files() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let before = home_files(temp.path())?;
    let missing = temp.path().join("missing");
    for home in [temp.path(), missing.as_path()] {
        let health = o4_health(
            home,
            &RouteRuntime::default(),
            crate::request_authority::RequestAuthority::OwnerLocalIpc,
        )?;
        assert_eq!(
            health["capabilities"]["adoptionResolutionContracts"],
            json!([])
        );
    }
    assert_eq!(home_files(temp.path())?, before);
    Ok(())
}

#[test]
fn o4_health_snapshot_never_substitutes_for_request_continuity() -> anyhow::Result<()> {
    use crate::request_authority::RequestAuthority;
    for corrupt in [false, true] {
        let temp = tempfile::tempdir()?;
        let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
        let request = schema_request(&conn);
        let runtime =
            crate::daemon::LiveSessionRuntime::try_with_coven_home(temp.path().to_path_buf())?;
        assert_eq!(
            o4_health(temp.path(), &runtime, RequestAuthority::OwnerLocalIpc)?["capabilities"]
                ["adoptionResolutionAuthorityId"],
            request.expected_authority_id
        );
        if corrupt {
            conn.execute_batch("DROP TRIGGER o4_authority_no_update; UPDATE adoption_resolution_authority SET authority_id='22222222-2222-4222-8222-222222222222'")?;
        } else {
            std::fs::write(
                temp.path().join("adoption-resolution.quarantine"),
                b"quarantine\n",
            )?;
        }
        let mut value = resolution();
        value["expectedAuthorityId"] = json!(request.expected_authority_id);
        for route in ["lookup", "return-or-fence"] {
            let response = o4_post(
                temp.path(),
                &format!("/api/v1/adoption-resolution/{route}"),
                &value.to_string(),
                &runtime,
            )?;
            assert_eq!(response.status, 409);
            assert_eq!(
                serde_json::from_str::<Value>(&response.body)?["error"]["code"],
                "adoption_resolution_authority_lost"
            );
        }
        assert_eq!(
            conn.query_row("SELECT count(*) FROM adoption_exclusions", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
    }
    Ok(())
}

#[test]
fn o4_health_invalid_schema_has_no_usable_tuple() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    conn.execute_batch("DROP TRIGGER o4_exclusion_guard")?;
    let runtime =
        crate::daemon::LiveSessionRuntime::try_with_coven_home(temp.path().to_path_buf())?;
    let health = o4_health(
        temp.path(),
        &runtime,
        crate::request_authority::RequestAuthority::OwnerLocalIpc,
    )?;
    assert_eq!(
        health["capabilities"]["adoptionResolutionContracts"],
        json!([])
    );
    assert!(health["capabilities"]["adoptionResolutionAuthorityId"].is_null());
    Ok(())
}

#[test]
#[cfg(unix)]
fn o4_health_does_not_touch_read_only_initialized_store() -> anyhow::Result<()> {
    use crate::api::SessionRuntime;
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    let runtime =
        crate::daemon::LiveSessionRuntime::try_with_coven_home(temp.path().to_path_buf())?;
    let before = home_files(temp.path())?;
    let changes = conn.total_changes();
    let transactions = runtime.event_writer_health().unwrap().transactions;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400))?;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o500))?;
    let result = o4_health(
        temp.path(),
        &runtime,
        crate::request_authority::RequestAuthority::OwnerLocalIpc,
    );
    let mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    assert_eq!(
        result?["capabilities"]["adoptionResolutionContracts"],
        json!([CONTRACT])
    );
    assert_eq!(mode, 0o400);
    assert_eq!(home_files(temp.path())?, before);
    assert_eq!(conn.total_changes(), changes);
    assert_eq!(
        runtime.event_writer_health().unwrap().transactions,
        transactions
    );
    Ok(())
}

#[test]
fn o4_health_migration_and_operator_restore_quarantine_survive_reopen() -> anyhow::Result<()> {
    use crate::request_authority::RequestAuthority;
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("coven.sqlite3");
    let conn = crate::store::open_store(&path)?;
    query_adoption(&conn, 0)?;
    // Reconstruct a pre-O4 store. Its retained adoption cannot establish that
    // an old daemon which passed commit has stopped its runtime work.
    reconstruct_pre_o4_schema(&conn)?;
    store::initialize(&conn)?;
    let state = store::read_authority(&conn)?;
    drop(conn);
    let conn = crate::store::open_store(&path)?;
    assert_eq!(store::read_authority(&conn)?.id, state.id);
    assert_eq!(
        store::check_authority(&conn, &state.id),
        Err(ResolutionError::AuthorityLost)
    );
    let runtime =
        crate::daemon::LiveSessionRuntime::try_with_coven_home(temp.path().to_path_buf())?;
    assert_eq!(
        o4_health(temp.path(), &runtime, RequestAuthority::OwnerLocalIpc)?["capabilities"]
            ["adoptionResolutionContracts"],
        json!([])
    );
    let clean = tempfile::tempdir()?;
    let clean_conn = crate::store::open_store(&clean.path().join("coven.sqlite3"))?;
    let clean_id = store::read_authority(&clean_conn)?.id;
    // Copied ids alone cannot detect a rollback. The supported restore
    // procedure must place this quarantine before starting the restored home.
    std::fs::write(
        clean.path().join("adoption-resolution.quarantine"),
        b"operator restore quarantine\n",
    )?;
    assert_eq!(
        store::check_authority(&clean_conn, &clean_id),
        Err(ResolutionError::AuthorityLost)
    );
    let runtime =
        crate::daemon::LiveSessionRuntime::try_with_coven_home(clean.path().to_path_buf())?;
    assert_eq!(
        o4_health(clean.path(), &runtime, RequestAuthority::OwnerLocalIpc)?["capabilities"]
            ["adoptionResolutionContracts"],
        json!([])
    );
    Ok(())
}

fn o4_launch_payload(request: &ResolutionRequest, project: &std::path::Path) -> Value {
    json!({"expectedAuthorityId":request.expected_authority_id,"projectRoot":project,"harness":"codex","prompt":"synthetic O4 prompt","familiarId":request.execution_binding.familiar_id,"executionBinding":request.execution_binding,"requestAdoption":request.request_adoption})
}

#[test]
fn o4_routes_require_owner_before_shape_or_store() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let absent = temp.path().join("absent");
    for route in [
        "lookup",
        "return-or-fence",
        "query",
        "adopted-sessions",
        "sessions/11111111-1111-4111-8111-111111111111/adopted-input",
    ] {
        let response = crate::api::handle_request_with_runtime_and_authority(
            "POST",
            &format!("/api/v1/adoption-resolution/{route}"),
            &absent,
            None,
            Some("{broken-private-sentinel"),
            &RouteRuntime::default(),
            crate::request_authority::RequestAuthority::Tcp,
        )?;
        assert_eq!(response.status, 403, "{}", response.body);
        let body: Value = serde_json::from_str(&response.body)?;
        assert_eq!(body["ok"], json!(false));
        assert_eq!(body["error"]["code"], json!("forbidden"));
        assert!(!response.body.contains("sentinel"));
        assert!(!absent.exists());
    }
    Ok(())
}

#[test]
fn o4_routes_lookup_and_fence_have_closed_envelopes_and_reject_raw_duplicates() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    let mut value = resolution();
    value["expectedAuthorityId"] = json!(request.expected_authority_id);
    let runtime = RouteRuntime::ready(&conn);
    let lookup = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/lookup",
        &value.to_string(),
        &runtime,
    )?;
    assert_eq!(lookup.status, 200, "{}", lookup.body);
    let body: Value = serde_json::from_str(&lookup.body)?;
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["data"]["disposition"], json!("unknown"));
    let fenced = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/return-or-fence",
        &value.to_string(),
        &runtime,
    )?;
    assert_eq!(fenced.status, 200, "{}", fenced.body);
    let body: Value = serde_json::from_str(&fenced.body)?;
    assert_eq!(body["data"]["disposition"], json!("proven-not-adopted"));
    let raw = value
        .to_string()
        .replacen("\"key\":", "\"key\":\"hidden-sentinel\",\"key\":", 1);
    let invalid = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/lookup",
        &raw,
        &runtime,
    )?;
    assert_eq!(invalid.status, 400, "{}", invalid.body);
    assert!(!invalid.body.contains("sentinel"));
    assert_eq!(
        runtime.launches.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(runtime.inputs.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn o4_routes_legacy_o3_admission_honors_fences_before_mutable_admission() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = schema_request(&conn);
    schema_fence(&conn, &request)?;
    let mut launch = o4_launch_payload(&request, &temp.path().join("nonexistent-project"));
    launch
        .as_object_mut()
        .unwrap()
        .remove("expectedAuthorityId");
    let runtime = RouteRuntime::ready(&conn);
    let response = o4_post(
        temp.path(),
        "/api/v1/adopted-sessions",
        &launch.to_string(),
        &runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        json!("request_adoption_fenced")
    );
    let mut input = request.clone();
    input.operation = crate::store::RequestAdoptionOperation::Input;
    input.session_id = Some(AUTHORITY.to_owned());
    input.request_adoption.key = "input:fenced".to_owned();
    insert_schema_session(&conn, &input)?;
    schema_fence(&conn, &input)?;
    let body = json!({"data":"synthetic input","executionBinding":input.execution_binding,"requestAdoption":input.request_adoption});
    let response = o4_post(
        temp.path(),
        &format!("/api/v1/sessions/{AUTHORITY}/adopted-input"),
        &body.to_string(),
        &runtime,
    )?;
    assert_eq!(response.status, 409, "{}", response.body);
    assert_eq!(
        serde_json::from_str::<Value>(&response.body)?["error"]["code"],
        json!("request_adoption_fenced")
    );
    assert_eq!(
        runtime.launches.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(runtime.inputs.lock().unwrap().is_empty());
    Ok(())
}

#[test]
fn o4_routes_authority_mismatch_refuses_original_mutations_before_admission() -> anyhow::Result<()>
{
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let mut request = schema_request(&conn);
    request.expected_authority_id = AUTHORITY.to_owned();
    let runtime = RouteRuntime::ready(&conn);
    for (path, body) in [
        (
            "/api/v1/adoption-resolution/adopted-sessions".to_owned(),
            o4_launch_payload(&request, &temp.path().join("absent")),
        ),
        (
            format!("/api/v1/adoption-resolution/sessions/{AUTHORITY}/adopted-input"),
            json!({"expectedAuthorityId":request.expected_authority_id,"data":"private-sentinel","executionBinding":request.execution_binding,"requestAdoption":request.request_adoption}),
        ),
    ] {
        let response = o4_post(temp.path(), &path, &body.to_string(), &runtime)?;
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["error"]["code"],
            json!("adoption_resolution_authority_lost")
        );
        assert!(!response.body.contains("sentinel"));
    }
    assert_eq!(
        conn.query_row("SELECT count(*) FROM request_adoptions", [], |row| row
            .get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        runtime.launches.load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    assert!(runtime.inputs.lock().unwrap().is_empty());
    Ok(())
}

fn prepare_route_home(home: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    std::fs::write(home.join("familiars.toml"),"[[familiar]]\nid = \"familiar-1\"\ndisplay_name = \"Synthetic\"\nrole = \"Code\"\ndescription = \"Test fixture\"\n")?;
    let project = home.join("project");
    std::fs::create_dir(&project)?;
    Ok(project)
}

fn fresh_route_request(conn: &rusqlite::Connection) -> ResolutionRequest {
    let mut request = schema_request(conn);
    request.execution_binding.expires_at = "2099-01-01T00:00:00Z".to_owned();
    request
}

#[test]
fn o4_routes_launch_input_replay_once_and_keep_pin_out_of_runtime_events() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project = prepare_route_home(temp.path())?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let request = fresh_route_request(&conn);
    let runtime = RouteRuntime::ready(&conn);
    let launch = o4_launch_payload(&request, &project);
    let first = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/adopted-sessions",
        &launch.to_string(),
        &runtime,
    )?;
    assert_eq!(first.status, 201, "{}", first.body);
    let record: Value = serde_json::from_str(&first.body)?;
    let id = record["id"].as_str().unwrap();
    let replay = o4_post(
        temp.path(),
        "/api/v1/adoption-resolution/adopted-sessions",
        &launch.to_string(),
        &runtime,
    )?;
    assert_eq!(replay.status, 200, "{}", replay.body);
    assert_eq!(
        runtime.launches.load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let mut adoption = request.request_adoption.clone();
    adoption.key = "input:one".to_owned();
    let input = json!({"expectedAuthorityId":request.expected_authority_id,"data":"one synthetic input","executionBinding":request.execution_binding,"requestAdoption":adoption});
    for status in [202, 200] {
        let response = o4_post(
            temp.path(),
            &format!("/api/v1/adoption-resolution/sessions/{id}/adopted-input"),
            &input.to_string(),
            &runtime,
        )?;
        assert_eq!(response.status, status, "{}", response.body);
    }
    assert_eq!(
        *runtime.inputs.lock().unwrap(),
        vec![json!({"data":"one synthetic input"})]
    );
    let payload: String = conn.query_row(
        "SELECT payload_json FROM events WHERE kind='input'",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(
        serde_json::from_str::<Value>(&payload)?,
        json!({"data":"one synthetic input"})
    );
    Ok(())
}

#[test]
fn o4_launch_and_input_pin_authority_in_final_transaction() -> anyhow::Result<()> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    for input in [false, true] {
        let temp = tempfile::tempdir()?;
        let project = prepare_route_home(temp.path())?;
        let path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&path)?;
        let mut request = fresh_route_request(&conn);
        if input {
            insert_schema_session(&conn, &request)?;
            conn.execute(
                "UPDATE sessions SET status='running' WHERE id=?1",
                [AUTHORITY],
            )?;
            request.request_adoption.key = "input:pin-race".to_owned();
        }
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        set_before_admission_commit(Some(Box::new(move || {
            let other = crate::store::open_initialized_store(&path).unwrap();
            other.execute_batch("DROP TRIGGER o4_authority_no_update; UPDATE adoption_resolution_authority SET authority_id='22222222-2222-4222-8222-222222222222';").unwrap();
            flag.store(true, Ordering::SeqCst);
        })));
        let runtime = RouteRuntime::ready(&conn);
        let (route, body) = if input {
            (
                format!("/api/v1/adoption-resolution/sessions/{AUTHORITY}/adopted-input"),
                json!({"expectedAuthorityId":request.expected_authority_id,"data":"private-sentinel","executionBinding":request.execution_binding,"requestAdoption":request.request_adoption}),
            )
        } else {
            (
                "/api/v1/adoption-resolution/adopted-sessions".to_owned(),
                o4_launch_payload(&request, &project),
            )
        };
        let response = o4_post(temp.path(), &route, &body.to_string(), &runtime)?;
        assert!(
            fired.load(Ordering::SeqCst),
            "did not reach final transaction: {}",
            response.body
        );
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["error"]["code"],
            json!("adoption_resolution_authority_lost")
        );
        assert!(!response.body.contains("sentinel"));
        assert_eq!(runtime.launches.load(Ordering::SeqCst), 0);
        assert!(runtime.inputs.lock().unwrap().is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM request_adoptions", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM session_input_leases", [], |row| row
                .get::<_, i64>(
                0
            ))?,
            0
        );
    }
    Ok(())
}

#[test]
fn o4_routes_final_transaction_observes_exclusion_from_writer_that_skipped_gate(
) -> anyhow::Result<()> {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    for input in [false, true] {
        let temp = tempfile::tempdir()?;
        let project = prepare_route_home(temp.path())?;
        let path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&path)?;
        let mut request = fresh_route_request(&conn);
        if input {
            insert_schema_session(&conn, &request)?;
            conn.execute(
                "UPDATE sessions SET status='running' WHERE id=?1",
                [AUTHORITY],
            )?;
            request.operation = crate::store::RequestAdoptionOperation::Input;
            request.session_id = Some(AUTHORITY.to_owned());
            request.request_adoption.key = "input:fence-race".to_owned();
        }
        let saved = request.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let flag = fired.clone();
        set_before_admission_commit(Some(Box::new(move || {
            let other = crate::store::open_initialized_store(&path).unwrap();
            schema_fence(&other, &saved).unwrap();
            flag.store(true, Ordering::SeqCst);
        })));
        let runtime = RouteRuntime::ready(&conn);
        let (route, body) = if input {
            (
                format!("/api/v1/adoption-resolution/sessions/{AUTHORITY}/adopted-input"),
                json!({"expectedAuthorityId":request.expected_authority_id,"data":"synthetic","executionBinding":request.execution_binding,"requestAdoption":request.request_adoption}),
            )
        } else {
            (
                "/api/v1/adoption-resolution/adopted-sessions".to_owned(),
                o4_launch_payload(&request, &project),
            )
        };
        let response = o4_post(temp.path(), &route, &body.to_string(), &runtime)?;
        assert!(
            fired.load(Ordering::SeqCst),
            "did not reach final transaction: {}",
            response.body
        );
        assert_eq!(response.status, 409, "{}", response.body);
        assert_eq!(
            serde_json::from_str::<Value>(&response.body)?["error"]["code"],
            json!("request_adoption_fenced")
        );
        assert_eq!(runtime.launches.load(Ordering::SeqCst), 0);
        assert!(runtime.inputs.lock().unwrap().is_empty());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM request_adoptions", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
    }
    Ok(())
}

#[test]
fn o4_routes_global_key_conflict_precedes_a_different_occupied_scope() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let conn = crate::store::open_store(&temp.path().join("coven.sqlite3"))?;
    let mut adopted = schema_request(&conn);
    adopted.request_adoption.key = "adopted:original".to_owned();
    insert_schema_session(&conn, &adopted)?;
    crate::store::insert_launch_adoption(
        &conn,
        "synthetic-adoption",
        AUTHORITY,
        &adopted.request_adoption,
        &adopted.execution_binding,
        "2026-11-03T00:00:00Z",
    )?;
    let mut excluded = adopted.clone();
    excluded.execution_binding.attempt_id = "other-attempt".to_owned();
    excluded.request_adoption.key = "hidden:fenced-key".to_owned();
    schema_fence(&conn, &excluded)?;
    let mut conflict = adopted;
    conflict.request_adoption.key = excluded.request_adoption.key;
    assert_eq!(
        store::read_exact(&conn, &conflict),
        Err(ResolutionError::Conflict("requestAdoption.key"))
    );
    match crate::store::resolve_launch_adoption(
        &conn,
        &conflict.request_adoption,
        &conflict.execution_binding,
    )? {
        crate::store::AdoptionResolution::Conflict { field } => {
            assert_eq!(field, "requestAdoption.key")
        }
        other => panic!("wrong conflict: {other:?}"),
    }
    Ok(())
}

fn insert_historical_reservation(
    conn: &rusqlite::Connection,
    b: &ExecutionBinding,
) -> anyhow::Result<()> {
    conn.execute("INSERT INTO request_adoptions(id,adoption_key,contract,operation,request_digest,session_id,execution_binding_json,principal_ref,project_digest,graph_id,node_id,attempt_id,adopted_at) VALUES('historical',NULL,NULL,'launch',?1,?2,?3,?4,?5,?6,?7,?8,'2026-11-03T00:00:00Z')", rusqlite::params![b.request_digest,AUTHORITY,serde_json::to_string(b)?,b.principal_ref,b.project_digest,b.graph_id,b.node_id,b.attempt_id])?;
    Ok(())
}

fn reconstruct_pre_o4_schema(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let names = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='trigger' AND name LIKE 'o4_%'")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for name in names {
        conn.execute_batch(&format!("DROP TRIGGER {name}"))?;
    }
    conn.execute_batch("DROP TABLE adoption_resolution_entries; DROP TABLE adoption_exclusions; DROP TABLE adoption_resolution_authority;")?;
    Ok(())
}

#[test]
fn o4_quarantined_migration_preserves_typed_rows_without_public_resolution() -> anyhow::Result<()> {
    for keyed in [true, false] {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("coven.sqlite3");
        let conn = crate::store::open_store(&path)?;
        let mut request = schema_request(&conn);
        insert_schema_session(&conn, &request)?;
        let b = &request.execution_binding;
        if keyed {
            crate::store::insert_launch_adoption(
                &conn,
                "predecessor",
                AUTHORITY,
                &request.request_adoption,
                b,
                "2026-11-03T00:00:00Z",
            )?;
        } else {
            insert_historical_reservation(&conn, b)?;
        }
        reconstruct_pre_o4_schema(&conn)?;
        drop(conn);
        // Simulate daemon startup explicitly. open_store caches initialized
        // paths, including the one used to construct this pre-O4 fixture.
        crate::store::initialize_store(&path)?;
        let conn = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        request.expected_authority_id = store::read_authority(&conn)?.id;
        store::assert_quarantined_evidence(
            &conn,
            &request,
            &query_request(&conn),
            keyed.then_some(AUTHORITY),
        )?;
    }
    // The disposable predecessor-binary control supplies a live, already
    // migrated fixture after old launch commit and before that daemon exits.
    if let Some(session) = std::env::var_os("COVEN_O4_TEST_PREDECESSOR_SESSION") {
        let conn = rusqlite::Connection::open_with_flags(
            "coven.sqlite3",
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let mut request = schema_request(&conn);
        request.execution_binding.expires_at = "2099-01-01T00:00:00Z".to_owned();
        store::assert_quarantined_evidence(
            &conn,
            &request,
            &query_request(&conn),
            Some(session.to_str().unwrap()),
        )?;
        eprintln!(
            "predecessor retained adoption matched typed request and discovery under quarantine"
        );
    }
    Ok(())
}
