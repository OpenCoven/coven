#[test]
fn work_requires_a_separate_exact_grant_and_never_changes_ordinary_launches() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.insert_str("/work review the folder");
    app.handle_input();
    assert!(app.work_pending());
    for incorrect in ["accept", "WORK", "yes", "go"] {
        app.insert_str(incorrect);
        app.handle_input();
        assert!(app.work_pending());
        assert!(client.launched.borrow().is_empty());
    }
    assert!(app.cancel_pending_cast_confirmation());
    assert!(!app.work_pending());
    app.insert_str("/work make a text file");
    app.handle_input();
    app.insert_str("work");
    app.handle_input();
    assert!(!app.work_pending());
    let work = client.launched.borrow()[0].clone();
    assert_eq!(work.work_root, std::env::current_dir().ok());
    assert_eq!(work.prompt, "make a text file");
    assert_eq!(work.harness, "codex");
    assert!(app.auto_retry_consumed);
    app.push_event_message(&terminal_event(2, &work.id, "exit"));
    app.insert_str("how did it go?");
    app.handle_input();
    assert_eq!(client.launched.borrow().len(), 2);
    assert!(client.launched.borrow()[1].work_root.is_none());
}

#[test]
fn work_keeps_cast_review_and_refuses_changed_conversations() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.insert_str("/work publish the package");
    app.handle_input();
    for answer in ["work", "accept"] {
        app.insert_str(answer);
        app.handle_input();
        assert!(app.work_pending());
        assert!(client.launched.borrow().is_empty());
    }
    app.harness_conversation_ids
        .insert("codex".into(), Uuid::new_v4().to_string());
    app.insert_str("work");
    app.handle_input();
    assert!(!app.work_pending());
    assert!(client.launched.borrow().is_empty());
}

#[test]
fn review_follow_up_is_an_editable_draft_bound_to_the_origin_across_restart() {
    let home = tempfile::tempdir().unwrap();
    let root = std::env::current_dir().unwrap();
    let mut session = test_session("s", "codex", "summary", "completed");
    session.project_root = root.to_str().unwrap().into();
    let thread = Uuid::new_v4().to_string();
    let clients = RecordingChatClient::with_session(session.clone());
    let open = || {
        App::new_with_state_and_project_root(
            vec![agent("claude", true), agent("codex", true)],
            Some(0),
            Box::new(clients.clone()),
            Some(home.path().into()),
            Some(root.clone()),
        )
    };
    let mut app = open();
    app.browser.open = true;
    app.stage_follow_up(session.clone(), "a.rs".into());
    assert!(!app.drafting_follow_up());
    app.harness_conversation_ids
        .insert("codex".into(), thread.clone());
    app.remember_origin("codex", "s");
    app.persist_conversations();
    drop(app);
    let mut app = open();
    app.insert_str("my draft");
    app.stage_follow_up(session.clone(), "a.rs".into());
    assert_eq!(app.input, "my draft");
    app.handle_interrupt();
    app.stage_follow_up(session.clone(), "a.rs".into());
    assert!(app.input.contains("a.rs"));
    assert!(clients.launched.borrow().is_empty());
    app.insert_str(" Focus on the test.");
    clients.sessions.borrow_mut()[0].archived_at = Some("now".into());
    app.handle_input();
    assert!(app.drafting_follow_up());
    assert!(clients.launched.borrow().is_empty());
    clients.sessions.borrow_mut()[0] = session;
    app.handle_input();
    let calls = clients.launched.borrow();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].harness, "codex");
    assert!(calls[0].prompt.ends_with("Focus on the test."));
    assert!(calls[0].work_root.is_none());
    assert_eq!(
        calls[0].conversation,
        Some(harness::ConversationHint::Resume { id: thread })
    );
    assert!(app.auto_retry_consumed);
    assert!(!app.drafting_follow_up());
    drop(calls);
    app.clear_transcript();
    assert!(open().origins.is_empty());
}
