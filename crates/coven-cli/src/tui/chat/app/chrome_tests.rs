#[test]
fn native_chrome_fits_and_keeps_drafts_and_controls_in_bounds() {
    use crate::tui::chat::render::{guide_key, ChatAction};
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.prefer_live_chat();
    app.insert_str("first 雨\nsecond");
    for (w, h) in [
        (28, 10),
        (36, 12),
        (44, 19),
        (56, 16),
        (66, 23),
        (78, 28),
        (104, 33),
        (132, 42),
        (191, 58),
    ] {
        let pane = ratatui::layout::Rect::new(0, 0, w, h);
        for mode in 0..5 {
            app.focus_chat = mode == 1;
            app.key_guide = mode == 2;
            app.input_mode = if mode == 3 {
                InputMode::AgentSelect
            } else {
                InputMode::Normal
            };
            let frame = render_app_plain(&mut app, w, h);
            assert!(app
                .chat_hits
                .iter()
                .all(|(r, _)| r.intersection(pane) == *r));
            if mode == 2 {
                assert!(app.chat_hits.iter().all(|(_, a)| matches!(
                    a,
                    ChatAction::Guide(_) | ChatAction::Key(crossterm::event::KeyCode::Esc)
                )));
                guide_key(&mut app, 'f');
                assert!(app.focus_chat && !app.key_guide);
            } else if mode == 3 {
                assert!(frame.contains("Harness"), "{w}x{h} {frame}");
                let mut esc = crossterm::event::Event::Key(crossterm::event::KeyCode::Esc.into());
                assert!(crate::tui::chat::render::home::route(&mut app, &mut esc));
                assert!(app.input_mode == InputMode::Normal);
            } else {
                assert!(frame.contains("second"), "{w}x{h} {frame}");
                if app.focus_chat {
                    assert!(frame.contains("F9"), "{frame}");
                }
                if w >= 96 && h >= 24 {
                    assert_eq!(frame.contains("Settings"), !app.focus_chat);
                    let line = frame.lines().next().unwrap();
                    assert_eq!(unicode_width::UnicodeWidthStr::width(line), usize::from(w));
                    assert!(line.ends_with('╮'), "{frame}");
                }
            }
            assert_eq!(app.input, "first 雨\nsecond");
        }
    }
    assert!(client.launched.borrow().is_empty());
}

#[test]
fn native_focus_never_exposes_an_approval_click_or_loses_scrollback() {
    use crate::tui::chat::render::ChatAction;
    use crossterm::event::KeyCode;
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.prefer_live_chat();
    for i in 0..30 {
        app.push_user_message(&format!("question {i}"));
        app.push_agent_message("claude", &format!("answer {i}"));
    }
    assert!(render_app_plain(&mut app, 132, 42).contains("answer 29"));
    app.scroll_offset = 15;
    app.handle_slash_command("/focus");
    let focused = render_app_plain(&mut app, 132, 42);
    assert!(focused.contains("newer messages") && app.focus_chat);
    assert_eq!(app.scroll_offset, 15);
    app.insert_str("publish the package");
    app.handle_input();
    assert!(app.has_pending_cast_confirmation());
    app.insert_str("accept");
    let frame = render_app_plain(&mut app, 96, 32);
    assert!(frame.contains("confirmation"));
    assert!(!app
        .chat_hits
        .iter()
        .any(|(_, action)| matches!(action, ChatAction::Key(KeyCode::Enter))));
    assert!(app.has_pending_cast_confirmation() && client.launched.borrow().is_empty());
}

#[test]
#[ignore = "manual frame latency measurement with a long conversation"]
fn measure_native_conversation_frames() {
    use ratatui::{backend::TestBackend, Terminal};
    for turns in [0, 100, 1000, 10_000] {
        for cold in [true, false] {
            let (mut app, _) = app_with_client(RecordingChatClient::default());
            app.prefer_live_chat();
            let mut terminal = Terminal::new(TestBackend::new(132, 42)).unwrap();
            for i in 0..turns {
                app.push_user_message(&format!("Check calculation number {i} for edge cases."));
                app.push_agent_message("claude","A list without values needs a guard before dividing by the length.\n```python\nif not values:\n    return None\n```");
            }
            app.insert_char('a');
            let mut times = Vec::new();
            for i in 0..105 {
                if cold {
                    app.transcript = Default::default();
                }
                let start = Instant::now();
                app.insert_char('x');
                terminal
                    .draw(|f| crate::tui::chat::render::render_ui(f, &mut app))
                    .unwrap();
                if i >= 5 {
                    times.push(start.elapsed());
                }
            }
            times.sort();
            println!(
                "{turns} turns cold={cold} 132x42 keystroke and draw median {:?} p95 {:?} p99 {:?} max {:?}",
                times[49], times[94], times[98],times[99]
            );
        }
    }
}

#[test]
fn cached_history_matches_a_cold_render_during_streaming_resize_and_clear() {
    let (mut app, _) = app_with_client(RecordingChatClient::default());
    app.prefer_live_chat();
    for i in 0..24 {
        app.push_user_message(&format!("input {i}"));
        app.push_agent_message("claude", &format!("answer {i}"));
        app.push_system_message("Session completed.");
        app.is_responding = i % 2 == 0;
        app.partial_reply = if app.is_responding {
            "partial reply".into()
        } else {
            String::new()
        };
        app.show_diagnostics = i % 5 == 0;
        app.focus_chat = i % 3 == 0;
        let w = if i % 7 == 0 { 44 } else { 132 };
        let warm = render_app_plain(&mut app, w, 42);
        app.transcript = Default::default();
        assert_eq!(warm, render_app_plain(&mut app, w, 42));
    }
    app.clear_transcript();
    let empty = render_app_plain(&mut app, 132, 42);
    assert!(!empty.contains("answer 23"));
}

#[test]
fn project_drawer_preserves_the_composer_and_scopes_clicks() {
    use crossterm::event::KeyCode as K;
    let (mut app, client) = app_with_client(RecordingChatClient::default());
    app.prefer_live_chat();
    app.project_root = Some("/tmp/project".into());
    app.insert_str("unsubmitted");
    let key = |app: &mut App, k: K| {
        crate::tui::chat::render::home::route(app, &mut crossterm::event::Event::Key(k.into()))
    };
    for i in 0..40 {
        let row = test_session(
            &i.to_string(),
            "claude",
            &format!("Record {i}"),
            "completed",
        );
        app.rail.rows.push((row.clone(), 1));
        app.sessions.push(row);
    }
    app.rebuild_session_overlay_entries();
    for (width, height) in [
        (28, 10),
        (57, 16),
        (101, 30),
        (102, 16),
        (132, 42),
        (230, 54),
    ] {
        render_app_plain(&mut app, width, height);
        let docked = width >= 96 && height >= 24;
        if docked && !app.rail.area.is_empty() {
            assert!(key(&mut app, K::F(6)));
            assert!(!render_app_plain(&mut app, width, height).contains("Settings"));
        }
        assert!(key(&mut app, K::F(6)));
        assert!(key(&mut app, K::End));
        let frame = render_app_plain(&mut app, width, height);
        assert!(
            frame.contains("Record 39") && frame.contains("Settings"),
            "{frame}"
        );
        assert!(key(&mut app, K::Esc));
        let frame = render_app_plain(&mut app, width, height);
        assert_eq!(frame.contains("Record 39"), width >= 96 && height >= 24);
        assert!(frame.contains("unsubmitted"), "{frame}");
        if docked {
            // F6 now collapses an already visible rail immediately.
            assert!(key(&mut app, K::F(6)));
            let collapsed = render_app_plain(&mut app, width, height);
            assert!(!collapsed.contains("Record 39") && collapsed.contains("unsubmitted"));
        }
        assert!(key(&mut app, K::F(6)) && key(&mut app, K::Left));
        let frame = render_app_plain(&mut app, width, height);
        assert!(!frame.contains("Record 39"));
        assert_eq!(app.input, "unsubmitted");
    }
    app.rail.rows[0].0.project_root = "/tmp/project-copy".into();
    app.open_rail_row(0);
    assert!(!app.browser.open);
    assert!(client.launched.borrow().is_empty());
}

#[test]
#[ignore = "manual streaming, cached typing, scroll and resize frame latency"]
fn measure_native_stream_frames() {
    use ratatui::{backend::TestBackend, layout::Rect, Terminal};
    let (mut app, _) = app_with_client(RecordingChatClient::default());
    app.prefer_live_chat();
    app.push_user_message("Check the code");
    app.is_responding = true;
    app.partial_reply = format!("## Result\n\n```rust\n{}", "let value = compute(42); // check\n".repeat(1450));
    let mut terminal = Terminal::new(TestBackend::new(132, 42)).unwrap();
    for workload in ["stream", "type", "scroll", "resize"] {
        let mut times = Vec::new();
        for i in 0..105 {
            let start = Instant::now();
            match workload {
                "stream" => app.partial_reply.push_str("let y = 1;\n"),
                "type" => app.insert_char('x'),
                "scroll" => app.scroll_offset = app.scroll_offset.saturating_sub(2),
                _ => {
                    let r = if i % 2 == 0 {Rect::new(0,0,80,24)} else {Rect::new(0,0,160,48)};
                    terminal.backend_mut().resize(r.width,r.height);
                    terminal.resize(r).unwrap();
                }
            }
            terminal.draw(|f| crate::tui::chat::render::render_ui(f, &mut app)).unwrap();
            if i>=5 {times.push(start.elapsed())}
        }
        times.sort();
        println!("{workload} large code block median {:?} p95 {:?} p99 {:?} max {:?}",times[49],times[94],times[98],times[99]);
    }
}
