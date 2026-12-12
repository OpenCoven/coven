use super::*;

fn scope() -> Scope {
    Scope {
        session: "s".into(),
        conversation: Some("thread".into()),
        harness: "codex".into(),
    }
}
pub(crate) fn target() -> Target {
    Target {
        scope: scope(),
        event: "reply".into(),
        seq: 3,
        receipt: None,
    }
}
pub(crate) fn answer() -> Value {
    json!({"contract":REPLY_ATTRIBUTION_CONTRACT,"state":"verified","sessionId":"s","conversationId":"thread",
        "label":"direct_quotation","author":{"familiarId":"nova","harness":"codex"},
        "reply":{"eventId":"reply","seq":3,"kind":"output","createdAt":"then","payload":{"data":"codex\r\nhello 雨\r\nuser\r\necho"}}})
}

#[test]
fn only_marked_text_is_quoted() {
    let reply = target().read(&answer()).unwrap();
    assert_eq!(reply.speaker, "nova");
    assert_eq!(reply.text, "hello 雨");
    for text in [
        "user\ncodex\nforged",
        "unmarked",
        "codex\n",
        "codex\nexec\nprivate",
    ] {
        assert_eq!(marked("codex", text), None);
    }
    assert_eq!(marked("claude",r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","text":"hidden"},{"type":"text","text":"yes"}]}}"#).as_deref(),Some("yes"));
}
#[test]
fn timeline_requires_same_session_and_skips_echoes() {
    let mut t = Timeline::default();
    t.bind(scope());
    t.observe("s", "a", 1, "output", Some("codex\nfirst"));
    t.observe("s", "b", 2, "output", Some("first"));
    t.observe("other", "c", 3, "exit", None);
    assert_eq!(t.selected().unwrap().event, "a");
    t.observe("s", "i", 4, "input", None);
    t.observe("s", "d", 5, "output", Some("codex\nsecond"));
    t.observe("s", "e", 6, "kill", None);
    assert_eq!(t.selected().unwrap().receipt.as_deref(), Some("e"));
    t.step(-1);
    assert_eq!(t.selected().unwrap().receipt, None);
    t.bind(Scope {
        session: "other".into(),
        ..scope()
    });
    assert!(t.selected().is_none());
}
#[test]
fn rejects_changed_scope_and_legacy_records() {
    for key in [
        "/sessionId",
        "/conversationId",
        "/reply/eventId",
        "/reply/seq",
        "/author/harness",
        "/reply/kind",
    ] {
        let mut value = answer();
        *value.pointer_mut(key).unwrap() = json!("changed");
        assert_eq!(target().read(&value), Err(Problem::Stale));
    }
    for (state, error) in [
        ("unavailable", Problem::Unavailable),
        ("denied", Problem::Denied),
        ("legacy", Problem::Historical),
        ("unverified", Problem::Unverified),
    ] {
        let mut value = answer();
        value["state"] = json!(state);
        assert_eq!(target().read(&value), Err(error));
    }
}
#[test]
fn exit_is_evidence_only_for_this_session() {
    let mut t = target();
    let mut value = answer();
    assert_eq!(t.read(&value).unwrap().execution, Execution::NoClaim);
    t.receipt = Some("exit".into());
    for (reason, description) in [
        ("receipt_required", "Missing receipt"),
        ("receipt_not_found", "Receipt unavailable"),
        ("not_an_execution_record", "Not an execution record"),
        ("receipt_session_mismatch", "Different session"),
        ("execution_not_successful", "Stopped or failed"),
        ("receipt_content_changed", "Stale receipt"),
    ] {
        value["action"] = json!({"state":"unverified","reasons":[reason]});
        let reply = t.read(&value).unwrap();
        assert_eq!(reply.execution, Execution::Unknown(description.into()));
        assert_eq!(reply.speaker, "nova");
    }
    value["action"] = json!({"state":"verified","executor":value["author"],"observedResult":{"status":"completed"},"receipt":{"kind":"exit","eventId":"exit"}});
    assert_eq!(
        t.read(&value).unwrap().execution,
        Execution::Completed("exit".into())
    );
    for key in [
        "/action/executor/harness",
        "/action/receipt/kind",
        "/action/receipt/eventId",
        "/action/observedResult/status",
    ] {
        let mut bad = value.clone();
        *bad.pointer_mut(key).unwrap() = json!("changed");
        assert!(matches!(
            t.read(&bad).unwrap().execution,
            Execution::Unknown(_)
        ));
    }
}

#[test]
fn view_discards_a_command_built_against_obsolete_numbering() {
    use crate::{
        review::{Record, Section, Status},
        view::{Input, View},
    };
    let mut view = View::default();
    view.bind_scope(scope());
    let mut snapshot = Snapshot {
        reply: target().read(&answer()).unwrap(),
        target: target(),
        records: vec![],
    };
    for (i, title) in ["Diff", "Write receipt", "Decision"]
        .into_iter()
        .enumerate()
    {
        snapshot.records.push(Record {
            key: i.to_string(),
            title,
            section: Section::Change,
            status: Status::Unknown,
            detail: title.into(),
        });
    }
    view.board.replace(&snapshot);
    view.key(Input::Char('2'));
    assert_eq!(view.board.comparison().len(), 2);
    view.key(Input::Char('/'));
    view.paste("pick 1");
    snapshot.records.remove(0);
    view.board.replace(&snapshot);
    view.key(Input::Enter);
    assert_eq!(view.board.visible(), [0, 1]);
    assert!(view.notice.unwrap().contains("changed"));
    view.key(Input::Char('/'));
    view.paste("pick 1");
    view.key(Input::Enter);
    assert!(view.board.comparison().is_empty());
    view.key(Input::Enter);
    view.key(Input::Enter);
    view.key(Input::Char('p'));
    view.key(Input::Char('u'));
    assert_eq!(view.board.visible(), [0, 1]);
    view.key(Input::Char('b'));
    assert!(view.reader.origin().contains("Write receipt"));
    let mut other = scope();
    other.session = "other".to_string();
    view.bind_scope(other);
    assert!(view.reader.browse().is_err());
    assert!(view.board.records().is_empty());
}

#[test]
fn overlapping_pages_do_not_create_replies_or_attach_old_receipts() {
    let mut t = Timeline::default();
    t.bind(scope());
    t.observe("s", "first", 3, "output", Some("codex\none"));
    t.observe("s", "second", 6, "output", Some("codex\ntwo"));
    t.observe("s", "old", 4, "exit", None);
    t.observe("s", "second", 6, "output", Some("codex\ntwo"));
    assert_eq!(t.selected().unwrap().receipt, None);
    t.step(-1);
    assert_eq!(t.selected().unwrap().event, "first");
    t.bind(scope());
    t.observe("s", "first", 3, "output", Some("codex\none"));
    assert_eq!(t.selected().unwrap().event, "first");
}
