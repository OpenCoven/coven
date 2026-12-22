#[test]
fn agy_chat_requires_opt_in_and_never_falls_back_to_the_default() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.insert_str("/run agy hello");
    app.handle_input();
    assert!(client.launched.borrow().is_empty());
    app.agents.push(agent("agy",true));
    app.prefer_live_chat();
    assert_eq!(app.active_agent_harness(),"claude");
    app.insert_str("/agent agy");
    app.handle_input();
    assert_eq!(app.active_agent_harness(),"agy");
    app.insert_str("publish the package");
    app.handle_input();
    assert!(app.has_pending_cast_confirmation());
    assert!(client.launched.borrow().is_empty());
    assert!(app.cancel_pending_cast_confirmation());
    app.insert_str("hello");
    app.handle_input();
    let session=app.active_session_id().unwrap().to_owned();
    let request=client.launched.borrow()[0].clone();
    assert_eq!(request.harness,"agy");
    assert_eq!(request.launch_mode,crate::harness::HarnessLaunchMode::Stream);
    assert!(request.conversation.is_none() && request.conversation_id.is_none() && request.work_root.is_none());
    app.push_event_message(&output_event(1,&session,"{\"type\":\"text_delta\",\"text\":\"Hi\"}\n"));
    assert_eq!(app.partial_reply,"Hi");
    app.push_event_message(&output_event(2,&session,"{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"Hi!\"}]}}\n{\"type\":\"result\",\"is_error\":false,\"permission_denials\":[{\"tool_name\":\"command\"}]}\n"));
    assert!(app.partial_reply.is_empty());
    assert_eq!(agent_text(&app).matches("Hi!").count(),1);
    assert!(app.messages.iter().any(|m|m.content.contains("denied action")));
    app.insert_str("again");
    app.handle_input();
    assert_eq!(client.launched.borrow().len(),1);
    assert!(client.calls.borrow().contains(&format!("input:{session}:again")));
    app.push_event_message(&terminal_event(3,&session,"exit"));
    app.insert_str("/agy fresh");
    app.handle_input();
    assert_eq!(client.launched.borrow().len(),2);
    assert!(client.launched.borrow()[1].conversation.is_none());
}

#[test]
fn agy_work_is_fresh_and_returns_to_the_read_only_stream() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.agents.push(agent("agy",true));
    let chat=app.run_harness_prompt("agy","hello").unwrap();
    let done="{\"type\":\"result\",\"is_error\":false}\n";
    app.push_event_message(&output_event(1,&chat.id,done));
    for command in ["/work edit notes","cancel","/work edit notes","yes"] {
        app.insert_str(command);
        app.handle_input();
        assert_eq!(client.launched.borrow().len(),1);
    }
    assert!(app.work_pending());
    app.insert_str("work");
    app.handle_input();
    assert!(app.editing_with_agy());
    let edit=app.active_session_id().unwrap().to_owned();
    assert_ne!(chat.id,edit);
    let request=client.launched.borrow()[1].clone();
    assert_eq!(request.harness,"agy");
    assert_eq!(request.work_root,std::env::current_dir().ok());
    assert_eq!(request.prompt,"edit notes");
    app.push_event_message(&output_event(1,&edit,done));
    app.push_event_message(&terminal_event(2,&edit,"exit"));
    app.insert_str("again");
    app.handle_input();
    assert!(client.calls.borrow().contains(&format!("input:{}:again",chat.id)));
    assert_eq!(client.launched.borrow().len(),2);
}

#[test]
fn agy_review_draft_cannot_revive_an_ended_or_external_stream() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.agents.push(agent("agy",true));
    let mut original=app.run_harness_prompt("agy","hello").unwrap();
    original.project_root=std::env::current_dir().unwrap().display().to_string();
    original.exit_code=None;
    client.sessions.borrow_mut()[0]=original.clone();
    app.push_event_message(&output_event(1,&original.id,"{\"type\":\"result\",\"is_error\":false}\n"));
    assert!(app.current_origin(&original));
    let mut external=original.clone();
    external.external=true;
    assert!(!app.current_origin(&external));
    app.stage_follow_up(original.clone(),"this reply".into());
    assert!(app.drafting_follow_up());
    app.push_event_message(&terminal_event(2,&original.id,"exit"));
    app.handle_input();
    assert!(!app.input.is_empty());
    assert_eq!(client.launched.borrow().len(),1);
    assert!(!client.calls.borrow().iter().any(|c|c.starts_with("input:")));
}

#[test]
fn idle_stream_keeps_work_explicit_and_separate() {
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    let chat = app.run_harness_prompt("claude","first").unwrap();
    app.push_event_message(&output_event(1,&chat.id,"{\"type\":\"result\",\"subtype\":\"success\"}\n"));
    app.insert_str("/work review the folder");
    app.handle_input();
    assert!(app.work_pending());
    assert_eq!(client.launched.borrow().len(),1);
    app.insert_str("work");
    app.handle_input();
    assert!(!app.work_pending());
    assert!(!app.browser.open);
    let launches=client.launched.borrow();
    assert_eq!(launches.len(),2);
    assert_eq!(launches[1].harness,"codex");
    assert_eq!(launches[1].work_root,std::env::current_dir().ok());
    assert_eq!(app.harness_stream_session_ids.get("claude"),Some(&chat.id));
}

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

#[test]
fn codex_header_after_startup_diagnostics_restores_the_review_origin() {
    let home = tempfile::tempdir().unwrap();
    let root = std::env::current_dir().unwrap();
    let thread = Uuid::new_v4().to_string();
    let header = format!(
        "2026-12-16T19:00:08.420942Z ERROR transport: offline\n\
         2026-12-16T19:00:08.421013Z  WARN startup: retry\n\
         WARNING: This thread is configured to ask a human for approval. Non-interactive.\n\
         - To review requests yourself, example\n\
         - To change the thread's saved reviewer, example\n\
         - To disable approval prompts for this and future turns, example\n\
         OpenAI Codex v0.177.4\r\n--------\r\nworkdir: /tmp\r\nmodel: example\r\n\
         session id: {thread}\r\n--------\r\nuser\r\nhello\r\n"
    );
    for split in [
        0,
        20,
        header.find("- To change").unwrap(),
        header.find("Codex").unwrap(),
        header.find(&thread).unwrap() + 9,
    ] {
        let client = RecordingChatClient::default();
        let (mut app, _) = app_with_persistence(client.clone(), home.path(), &root);
        app.insert_str("hello");
        app.handle_input();
        let session = app.active_session_id().unwrap().to_string();
        let (first, second) = header.split_at(split);
        app.push_event_message(&output_event(1, &session, first));
        assert!(!app.harness_conversation_ids.contains_key("codex"));
        app.push_event_message(&output_event(2, &session, second));
        app.push_event_message(&terminal_event(3, &session, "exit"));
        drop(app);
        let (mut reopened, _) = app_with_persistence(client, home.path(), &root);
        assert_eq!(
            reopened.harness_conversation_ids.get("codex"),
            Some(&thread),
            "split {split}"
        );
        let mut record = test_session(&session, "codex", "hello", "completed");
        record.project_root = root.to_string_lossy().into_owned();
        reopened.stage_follow_up(record, "sample.py".into());
        assert!(reopened.drafting_follow_up());
        reopened.clear_transcript();
    }
}

#[test]
fn codex_header_cannot_reopen_from_later_output_or_after_reset() {
    let thread = Uuid::new_v4();
    let banner = format!("OpenAI Codex v1\nsession id: {thread}\n");
    for boundary in [
        "user",
        "codex",
        "exec",
        "apply patch",
        "unrelated output",
        "WARNING: This thread is configured to ask a human for approval.",
        "- To review requests yourself, unrelated",
        "WARNING: generic",
        "session id: invalid",
        "/new",
        "/clear",
    ] {
        let (mut app, _) = app_with_client(RecordingChatClient::default());
        app.active_agent = Some(0);
        app.insert_str("hello");
        app.handle_input();
        let session = app.active_session_id().unwrap().to_string();
        app.push_event_message(&output_event(1, &session, "OpenAI Codex v1\n"));
        match boundary {
            "/new" => app.start_new_conversation(),
            "/clear" => app.clear_transcript(),
            _ => app.push_event_message(&output_event(2, &session, &format!("{boundary}\n"))),
        }
        app.push_event_message(&output_event(3, &session, &banner));
        assert!(
            !app.harness_conversation_ids.contains_key("codex"),
            "{boundary}"
        );
        assert!(app.origins.is_empty());
    }
}

#[test]
fn codex_header_waits_for_complete_lines_and_ignores_unrelated_sessions() {
    let (mut app, _) = app_with_client(RecordingChatClient::default());
    app.active_agent = Some(0);
    app.insert_str("hello");
    app.handle_input();
    let session = app.active_session_id().unwrap().to_string();
    let thread = Uuid::new_v4().to_string();
    let unrelated = format!("session id: {}\n", Uuid::new_v4());
    app.push_event_message(&output_event(1, "another-session", &unrelated));
    app.push_event_message(&output_event(2, &session, &format!("session id: {thread}")));
    assert!(!app.harness_conversation_ids.contains_key("codex"));
    app.push_event_message(&terminal_event(3, &session, "exit"));
    assert_eq!(app.harness_conversation_ids.get("codex"), Some(&thread));
    assert_eq!(app.origins[0].session, session);
}
