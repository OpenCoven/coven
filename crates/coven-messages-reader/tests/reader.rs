use coven_messages_reader::{MessageKey, Pending, Reader, SyntheticSource};
use serde_json::{json, Value};

fn deliver(pending: Pending<'_>) -> Value {
    let mut result = None;
    pending.enqueue(|reply| result = Some(serde_json::to_value(reply).unwrap()));
    result.expect("one synchronous enqueue decision")
}

fn request(reader: &Reader, body: Value) -> Value {
    deliver(reader.prepare_json(&serde_json::to_vec(&body).unwrap()))
}

fn refused(reply: &Value, code: &str) {
    assert_eq!(reply, &json!({"op":"error", "code":code}));
}

fn fixture() -> (Reader, MessageKey) {
    let mut source = SyntheticSource::default();
    let a = source.conversation("Alpha");
    let b = source.conversation("Beta");
    let key = source.message(a, 100, "shared phrase in Alpha").unwrap();
    source.message(b, 101, "shared phrase in Beta").unwrap();
    (Reader::new(source), key)
}

struct Scope {
    view: Value,
    choices: Value,
    selection: Value,
}

impl Scope {
    fn open(reader: &Reader) -> Self {
        let opened = request(reader, json!({"op":"open"}));
        assert_eq!(opened["op"], "opened");
        let view = opened["view"].clone();
        let listed = request(reader, json!({"op":"listConversations","view":view}));
        assert_eq!(listed["op"], "conversations");
        let choices = listed["conversations"].clone();
        let selection = select(reader, &view, &choices[0]["conversation"]);
        Self {
            view,
            choices,
            selection,
        }
    }

    fn search(&self, query: &str) -> Value {
        json!({"op":"search","view":self.view,"selection":self.selection,"query":query})
    }

    fn revalidate(&self, revision: &Value) -> Value {
        json!({"op":"revalidate","view":self.view,"selection":self.selection,"revision":revision})
    }
}

fn select(reader: &Reader, view: &Value, conversation: &Value) -> Value {
    let reply = request(
        reader,
        json!({"op":"select","view":view,"conversation":conversation}),
    );
    assert_eq!(reply["op"], "selected");
    reply["selection"].clone()
}

#[test]
fn same_phrase_stays_in_one_selection_and_old_handles_never_revive() {
    let (reader, _) = fixture();
    let scope = Scope::open(&reader);
    assert_eq!(scope.choices[0]["label"], "Alpha");
    assert_eq!(scope.choices[1]["label"], "Beta");
    assert!(!scope.choices.to_string().contains("shared phrase"));
    let first = request(&reader, scope.search("shared phrase"));
    let revision = &first["rows"][0]["revision"];
    assert!(revision.is_string());
    assert_eq!(
        first,
        json!({"op":"results","rows":[{"text":"shared phrase in Alpha","sentAtMs":100,"revision":revision}]})
    );
    assert_eq!(
        request(&reader, scope.revalidate(revision)),
        json!({"op":"current","row":first["rows"][0]})
    );
    let beta = select(&reader, &scope.view, &scope.choices[1]["conversation"]);
    refused(
        &request(&reader, scope.search("shared")),
        "invalidSelection",
    );
    let mut second = scope.search("shared");
    second["selection"] = beta;
    let result = request(&reader, second);
    assert_eq!(result["rows"].as_array().unwrap().len(), 1);
    assert_eq!(result["rows"][0]["text"], "shared phrase in Beta");
    let again = select(&reader, &scope.view, &scope.choices[0]["conversation"]);
    assert_ne!(again, scope.selection);
    let mut old = scope.revalidate(revision);
    old["selection"] = again;
    refused(&request(&reader, old), "invalidRevision");
    refused(
        &request(&reader, scope.search("shared")),
        "invalidSelection",
    );
}

#[test]
fn missing_forged_wrong_view_and_disconnected_handles_return_no_content() {
    let (reader, _) = fixture();
    let (other, _) = fixture();
    let original = Scope::open(&reader);
    let foreign = Scope::open(&other);
    let fake = "00000000-0000-0000-0000-000000000000";
    for bad in [
        json!({"op":"search","query":"shared","view":original.view}),
        json!({"op":"search","query":"shared","selection":original.selection}),
        json!({"op":"search","query":"shared","selection":"bad","view":original.view}),
        json!({"op":"search","query":"shared","selection":original.selection,"view":original.view,"conversation":"extra"}),
        json!({"op":"listConversations"}),
        json!({"op":"select","view":original.view}),
        json!({"op":"revalidate","view":original.view,"selection":original.selection}),
    ] {
        refused(&request(&reader, bad), "invalidRequest");
    }
    refused(&request(&reader, foreign.search("shared")), "invalidView");
    refused(
        &request(&reader, json!({"op":"listConversations","view":fake})),
        "invalidView",
    );
    for value in [json!(fake), foreign.selection] {
        let mut bad = original.search("shared");
        bad["selection"] = value;
        refused(&request(&reader, bad), "invalidSelection");
    }
    refused(
        &request(&reader, original.revalidate(&json!(fake))),
        "invalidRevision",
    );
    let new = Scope::open(&reader);
    refused(&request(&reader, original.search("shared")), "invalidView");
    refused(
        &request(
            &reader,
            json!({"op":"select","view":new.view,"conversation":original.choices[0]["conversation"]}),
        ),
        "invalidConversation",
    );
    reader.invalidate();
    refused(&request(&reader, new.search("shared")), "accessRevoked");
    refused(&request(&reader, json!({"op":"open"})), "accessRevoked");
}

#[test]
fn edits_withdrawals_and_removals_require_fresh_results() {
    for action in ["edit", "withdraw", "remove"] {
        let (reader, key) = fixture();
        let scope = Scope::open(&reader);
        let page = request(&reader, scope.search("shared"));
        let old = scope.revalidate(&page["rows"][0]["revision"]);
        reader.change_fixture(|source| match action {
            "edit" => source.edit(key, "new wording"),
            "withdraw" => source.withdraw(key),
            _ => source.remove(key),
        });
        refused(&request(&reader, old.clone()), "invalidRevision");
        assert_eq!(request(&reader, scope.search("shared"))["rows"], json!([]));
        if action == "edit" {
            let fresh = request(&reader, scope.search("new"));
            assert_eq!(fresh["rows"][0]["text"], "new wording");
            reader.change_fixture(|source| source.edit(key, "shared phrase in Alpha"));
            refused(&request(&reader, old), "invalidRevision");
        }
    }
}

#[test]
fn completed_search_and_revalidation_never_queue_rows_after_acknowledged_change() {
    for change in ["select", "close", "revoke", "disconnect", "edit"] {
        for revalidate in [false, true] {
            let (reader, key) = fixture();
            let scope = Scope::open(&reader);
            let read = if revalidate {
                let page = request(&reader, scope.search("shared"));
                scope.revalidate(&page["rows"][0]["revision"])
            } else {
                scope.search("shared")
            };
            // prepare_json completes the source read. Hold only the opaque
            // pending reply. Join the control thread before releasing it.
            let held = reader.prepare_json(&serde_json::to_vec(&read).unwrap());
            std::thread::scope(|threads| {
                threads
                    .spawn(|| match change {
                        "select" => {
                            select(&reader, &scope.view, &scope.choices[1]["conversation"]);
                        }
                        "close" => {
                            let closed = request(&reader, json!({"op":"close","view":scope.view}));
                            assert_eq!(closed, json!({"op":"closed"}));
                        }
                        "revoke" => reader.revoke_access(),
                        "disconnect" => reader.invalidate(),
                        _ => reader.change_fixture(|source| source.edit(key, "replacement")),
                    })
                    .join()
                    .unwrap();
            });
            let reply = deliver(held);
            refused(
                &reply,
                if matches!(change, "revoke" | "disconnect") {
                    "accessRevoked"
                } else {
                    "staleRead"
                },
            );
            if change == "close" {
                refused(&request(&reader, scope.search("shared")), "invalidView");
            }
        }
    }
}

#[test]
fn search_is_literal_normalized_and_blank_is_not_match_all() {
    let mut source = SyntheticSource::default();
    let a = source.conversation("A");
    source.message(a, 1, "Cafe\u{301} %_.*[ok]").unwrap();
    source.message(a, 2, "other").unwrap();
    let reader = Reader::new(source);
    let scope = Scope::open(&reader);
    for blank in ["", " \t\n", "\u{2003}"] {
        refused(&request(&reader, scope.search(blank)), "blankQuery");
    }
    for query in ["Café", "Cafe\u{301}", "%_", ".*", "[ok]"] {
        let page = request(&reader, scope.search(query));
        assert_eq!(page["rows"].as_array().unwrap().len(), 1);
        assert_eq!(page["rows"][0]["text"], "Cafe\u{301} %_.*[ok]");
    }
    assert_eq!(request(&reader, scope.search("café"))["rows"], json!([]));
}

#[test]
fn equal_timestamps_use_stable_source_order_and_the_cap_follows_filtering_and_sorting() {
    let mut source = SyntheticSource::default();
    let a = source.conversation("A");
    for i in 0..30 {
        source.message(a, i / 2, format!("match {i}")).unwrap();
        source.message(a, 100 + i, "unrelated").unwrap();
    }
    let reader = Reader::new(source);
    let scope = Scope::open(&reader);
    for _ in 0..2 {
        let page = request(&reader, scope.search("match"));
        let texts: Vec<_> = page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["text"].as_str().unwrap())
            .collect();
        let expected: Vec<_> = (0..15)
            .rev()
            .flat_map(|i| [2 * i, 2 * i + 1])
            .take(25)
            .map(|i| format!("match {i}"))
            .collect();
        assert_eq!(texts, expected);
    }
}

#[test]
fn a_held_list_cannot_deliver_labels_after_close_or_reopen() {
    let (reader, _) = fixture();
    let scope = Scope::open(&reader);
    let held = reader.prepare_json(
        &serde_json::to_vec(&json!({
            "op":"listConversations","view":scope.view
        }))
        .unwrap(),
    );
    assert_eq!(
        request(&reader, json!({"op":"close","view":scope.view})),
        json!({"op":"closed"})
    );
    let fresh = Scope::open(&reader);
    assert_ne!(scope.view, fresh.view);
    refused(&deliver(held), "staleRead");
}

#[test]
fn only_the_six_read_protocol_operations_are_accepted() {
    let (reader, _) = fixture();
    for payload in [
        json!({"op":"open","source":"live"}),
        json!({"op":"edit","text":"private-marker"}),
        json!({"op":"revokeAccess"}),
        json!({"op":"search","query":"private-marker","view":null}),
    ] {
        refused(&request(&reader, payload), "invalidRequest");
    }
    refused(&deliver(reader.prepare_json(b"{")), "invalidRequest");
}
