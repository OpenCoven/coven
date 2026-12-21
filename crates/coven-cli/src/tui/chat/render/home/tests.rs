use super::*;
use crate::tui::chat::app::{
    tests::{test_session, RecordingChatClient},
    AgentInfo,
};
use crossterm::event::{
    Event, KeyCode as K, KeyEvent, KeyModifiers as Mods, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::{backend::TestBackend, Terminal};

fn setup() -> (App, RecordingChatClient) {
    let client = RecordingChatClient::default();
    let agents = ["claude", "codex"]
        .into_iter()
        .map(|id| AgentInfo {
            id: id.into(),
            harness: id.into(),
            label: id.into(),
            available: true,
            supports_chat_resume: true,
        })
        .collect();
    let mut app = App::new_with_state(agents, Some(0), Box::new(client.clone()), None);
    app.home.enable();
    refresh(&mut app);
    (app, client)
}
fn render(app: &mut App, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| super::super::render_ui(f, app)).unwrap();
    super::super::buffer_to_plain_text(t.backend().buffer())
}
fn press(app: &mut App, k: K) -> bool {
    route(app, &mut Event::Key(k.into()))
}
fn alt(app: &mut App, c: char) -> bool {
    route(app, &mut Event::Key(KeyEvent::new(K::Char(c), Mods::ALT)))
}
fn click(app: &mut App, a: Action) -> bool {
    let &(r, _) = app
        .home
        .hits
        .iter()
        .rev()
        .find(|(_, x)| *x == a)
        .expect("visible action");
    route(
        app,
        &mut Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + r.width / 2,
            row: r.y + r.height / 2,
            modifiers: Mods::NONE,
        }),
    )
}
#[test]
fn focus_tracks_both_terminal_edges_and_restores_the_docked_draft() {
    let (mut app, _) = setup();
    app.insert_str("draft");
    app.is_responding = true;
    app.partial_reply = "open response ".repeat(35);
    app.focus_chat = true;
    for (w, h) in [(132, 42), (256, 80), (32, 9), (80, 24), (200, 60), (96, 24)] {
        let grid = render(&mut app, w, h);
        assert!(app.rail.area.is_empty());
        assert!(grid.contains("draft"));
        assert!(app.home.at(0, 1) == Some(Action::Focus));
        let edges = grid
            .lines()
            .filter(|l| l.starts_with('╭') && l.ends_with('╮') && l.width() == usize::from(w))
            .count();
        assert!(edges >= if h >= 24 { 2 } else { 1 }, "{w}x{h}: {grid}");
    }
    assert!(click(&mut app, Action::Focus));
    assert!(render(&mut app, 132, 42).contains("draft"));
    assert!(!app.rail.area.is_empty());
}

#[test]
fn renderer_handles_short_and_narrow_terminals_and_unicode() {
    let (mut app, _) = setup();
    for (w, h) in [
        (9, 4),
        (27, 8),
        (28, 9),
        (31, 11),
        (32, 9),
        (40, 12),
        (60, 18),
        (80, 24),
        (100, 30),
        (120, 40),
        (132, 42),
        (160, 48),
        (200, 60),
        (256, 80),
        (256, 9),
        (32, 80),
        (32, 12),
        (33, 13),
        (48, 17),
        (52, 22),
        (95, 30),
        (96, 24),
        (115, 40),
        (260, 81),
    ] {
        app.home.close();
        app.input.clear();
        app.cursor_pos = 0;
        render(&mut app, w, h);
        if w < 28 || h < 9 {
            assert!(press(&mut app, K::Enter));
            continue;
        }
        app.insert_str("hello こんにちは ☕\nwith another line\n🔎");
        for m in [
            Menu::Orders,
            Menu::Harness,
            Menu::Settings,
            Menu::New,
            Menu::File,
            Menu::Preview,
            Menu::Closed,
        ] {
            app.home.open(m, 0);
            render(&mut app, w, h);
            assert!(app
                .home
                .hits
                .iter()
                .all(|(r, _)| r.right() <= w && r.bottom() <= h));
        }
    }
}
#[test]
fn selecting_a_profile_and_harness_preserves_draft_without_launching() {
    let (mut app, client) = setup();
    let calls = client.calls.borrow().len();
    app.insert_str("a draft");
    assert!(alt(&mut app, 'f'));
    press(&mut app, K::Right);
    press(&mut app, K::Enter);
    assert_eq!(app.home.order, 1);
    assert_eq!(app.active_agent_harness(), "claude");
    assert!(alt(&mut app, 'h'));
    press(&mut app, K::Down);
    press(&mut app, K::Enter);
    assert_eq!(app.active_agent_harness(), "codex");
    assert_eq!(app.input, "a draft");
    assert_eq!(client.calls.borrow().len(), calls);
    assert!(app.active_session_id().is_none());
    assert!(app.home.authors.is_empty());
}
#[test]
fn rail_click_regions_do_not_leak_to_composer() {
    let (mut app, _) = setup();
    render(&mut app, 75, 26);
    assert!(click(&mut app, Action::Rail));
    let screen = render(&mut app, 75, 26);
    assert!(screen.contains("Settings"));
    assert!(app.home.drawer);
    assert!(!app.home.hits.iter().any(|(_, a)| *a == Action::Voice));
    assert!(click(&mut app, Action::Settings));
    render(&mut app, 75, 26);
    let paused = app.home.paused;
    assert!(click(&mut app, Action::Item(0)));
    assert_ne!(paused, app.home.paused);
    assert!(press(&mut app, K::Esc));
    assert!(press(&mut app, K::Esc));
    assert!(!app.home.drawer);
    assert!(app.home.menu == Menu::Closed);
}
#[test]
fn only_cwd_chats_are_visible_and_the_directory_is_not_a_control() {
    let (mut app, client) = setup();
    app.project_root = Some("/work/coven".into());
    for (id, path, title) in [
        ("other", "/other/coven", "Edge cases"),
        ("here", "/work/coven", "My chat"),
    ] {
        let mut row = test_session(id, "codex", title, "completed");
        row.project_root = path.into();
        client.sessions.borrow_mut().push(row);
    }
    app.refresh_sessions();
    let calls = client.calls.borrow().len();
    let before = app.project_root.clone();
    app.insert_str("Keep me");
    assert!(!render(&mut app, 134, 35).contains("Edge cases"));
    let screen = render(&mut app, 134, 35);
    assert!(screen.contains("/work/coven") && screen.contains("My chat"));
    assert_eq!(
        app.home.visible_sessions.values().collect::<Vec<_>>(),
        vec!["here"]
    );
    assert!(!press(&mut app, K::F(7)));
    assert_eq!(app.input, "Keep me");
    assert_eq!(app.project_root, before);
    assert!(app.active_session_id().is_none());
    assert_eq!(client.calls.borrow().len(), calls);
}
#[test]
fn motion_stops_offscreen_and_normal_routes_are_untouched() {
    let (mut app, _) = setup();
    app.home.paused = true;
    assert!(delay(&app).is_none());
    assert!(!advance(&mut app));
    app.home.paused = false;
    assert!(delay(&app).is_some());
    assert!(alt(&mut app, 'm'));
    assert_eq!(app.home.motif, 1);
    assert!(!press(&mut app, K::F(3)));
    app.browser.open = true;
    assert!(delay(&app).is_none());
    assert!(!alt(&mut app, 'm'));
    app.browser.open = false;
    app.home.enabled = false;
    assert!(!press(&mut app, K::F(6)));
    assert!(delay(&app).is_none());
}
fn complete_check(app: &mut App) {
    // A hang guard only. Wait for completion, never for an assumed duration.
    let start = Instant::now();
    while app.home.attachment_job.is_some() {
        advance(app);
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "file check hung for {:?}",
            start.elapsed()
        );
        std::thread::yield_now();
    }
}

#[test]
fn changing_a_pending_attachment_draft_cancels_delivery_even_if_restored() {
    let (mut app, client) = setup();
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note.md"), "data").unwrap();
    app.project_root = Some(root.path().into());
    app.home.file = Some(attachment::stage(Some(root.path()), "note.md").unwrap());
    app.insert_str("Read");
    let calls = client.calls.borrow().len();
    assert!(press(&mut app, K::Enter));
    assert!(press(&mut app, K::Enter));
    press(&mut app, K::Char('s'));
    app.insert_str("s");
    app.delete_char_before_cursor();
    complete_check(&mut app);
    assert_eq!(app.input, "Read");
    assert!(app.home.file.is_some());
    assert_eq!(client.calls.borrow().len(), calls);
}

#[test]
fn modified_attachment_stays_local_and_draft_survives() {
    let (mut app, client) = setup();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("note.md");
    std::fs::write(&file, "a").unwrap();
    app.project_root = Some(root.path().into());
    app.insert_str("Read");
    alt(&mut app, 'a');
    assert!(route(&mut app, &mut Event::Paste("note.md".into())));
    press(&mut app, K::Enter);
    complete_check(&mut app);
    assert!(app.home.file.is_some());
    let calls = client.calls.borrow().len();
    std::fs::write(&file, "b").unwrap();
    assert!(press(&mut app, K::Enter));
    complete_check(&mut app);
    assert_eq!(app.input, "Read");
    assert_eq!(client.calls.borrow().len(), calls);
    assert!(app.home.file.is_some());
    press(&mut app, K::Esc);
    assert!(app.home.file.is_none());
}

#[test]
fn editing_and_wrapping_preserve_grapheme_clusters() {
    let (mut app, _) = setup();
    app.insert_str("a👩‍💻e\u{301}界");
    app.move_cursor_left();
    app.delete_char_before_cursor();
    assert_eq!(app.input, "a👩‍💻界");
    app.move_cursor_left();
    assert_eq!(app.cursor_pos, 1);
    app.delete_char_at_cursor();
    assert_eq!(app.input, "a界");
    let text = "猫👩‍💻e\u{301}";
    let entry = super::super::Composer::new(text, text.len(), 4);
    assert_eq!(entry.rows, ["猫👩‍💻", "e\u{301}"]);
    assert_eq!(entry.caret, (1, 1));
}

#[test]
fn rail_edges_follow_project_groups_and_leave_composer_outline_intact() {
    let (mut app, _) = setup();
    for (w, h) in [(137, 69), (120, 40), (100, 30), (96, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal
            .draw(|f| super::super::render_ui(f, &mut app))
            .unwrap();
        let buf = terminal.backend().buffer();
        let at = |x, y| buf[(x, y)].symbol();
        assert_eq!(
            [at(1, 1), at(5, 1), at(1, 3), at(5, 3)],
            ["╭", "╮", "╰", "╯"]
        );
        assert!(app.home.at(8, 1).is_none());
        let avatar = app
            .home
            .hits
            .iter()
            .find(|(_, a)| *a == Action::Order)
            .unwrap()
            .0;
        assert_eq!(avatar.bottom(), h - 3);
        assert_eq!(at(app.home.rail_width, h - 1), "╰");
        assert_eq!(at(w - 1, h - 1), "╯");
        for x in avatar.left()..avatar.right() {
            assert_eq!(at(x, avatar.top() - 1), "─");
            assert_eq!(at(x, avatar.bottom()), "─");
        }
    }
}

#[test]
fn rail_controls_use_sessions_tokens_before_palette_conversion() {
    let (mut app, _) = setup();
    // Test the renderer directly. A non-TTY test runner strips all RGB
    // values from the final frame, independently of how they were blended.
    for (w, h) in [(32, 24), (35, 40), (36, 80)] {
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        panel::rail(&mut buf, &mut app, area);
        assert_eq!(buf[(0, h - 2)].bg, buf[(1, h - 2)].bg);
        assert_ne!(buf[(0, h - 2)].bg, buf[(0, h - 1)].bg);
        assert_eq!(buf[(1, 1)].fg, theme::collections::EDGE);
        assert_eq!(buf[(2, 2)].bg, theme::collections::TILE);
        assert_ne!(buf[(8, 2)].bg, theme::collections::TILE);
        assert_eq!(buf[(8, 2)].bg, buf[(25, 2)].bg);
    }
}

#[test]
fn rail_toggle_uses_one_press_in_either_direction() {
    let (mut app, _) = setup();
    app.insert_str("draft");
    for collapsed in [false, true, false] {
        let grid = render(&mut app, 144, 40);
        assert_eq!(app.rail.area.is_empty(), collapsed);
        assert_eq!(grid.contains("Settings"), !collapsed);
        assert_eq!(app.input, "draft");
        let rect = app
            .home
            .hits
            .iter()
            .find(|(_, a)| *a == Action::Rail)
            .unwrap()
            .0;
        assert_eq!((rect.width, rect.height), (5, 3));
        if !collapsed {
            assert!(app.home.at(app.home.rail_width - 3, 3) == Some(Action::New));
        }
        assert!(press(&mut app, K::F(6)));
    }
}

#[test]
fn model_picker_rejects_options_and_applies_only_to_selected_harness() {
    let (mut app, _) = setup();
    app.insert_str("unsent");
    render(&mut app, 200, 60);
    assert!(click(&mut app, Action::Harness));
    assert!(render(&mut app, 200, 60).contains("Model · default"));
    assert!(click(&mut app, Action::Item(2)));
    assert!(route(
        &mut app,
        &mut Event::Paste("provider/--option".into())
    ));
    press(&mut app, K::Enter);
    assert!(render(&mut app, 80, 24).contains("Invalid model ID"));
    app.home.path.clear();
    assert!(route(&mut app, &mut Event::Paste("sonnet".into())));
    assert!(click(&mut app, Action::Item(0)));
    assert_eq!(app.home.models["claude"], "sonnet");
    assert!(!app.home.models.contains_key("codex"));
    assert_eq!(app.input, "unsent");
}

#[test]
fn motion_corners_blend_both_samples_and_preserve_art() {
    let area = Rect::new(3, 2, 80, 24);
    let mut buf = Buffer::empty(area);
    fill(&mut buf, area, INK);
    buf[(4, 3)].set_char('✦');
    buf[(81, 3)].set_char('▀').set_fg(DIM);
    soften_corners(&mut buf, area);
    assert_eq!(buf[(4, 3)].symbol(), "✦");
    assert_ne!(buf[(81, 3)].fg, buf[(81, 3)].bg);
    assert_eq!(buf[(3, 2)].bg, BG);
    assert_eq!(buf[(9, 2)].bg, INK);
    for x in 3..9 {
        let upper = &buf[(x, 2)];
        let lower = &buf[(85 - x, 25)];
        assert_eq!((upper.fg, upper.bg), (lower.bg, lower.fg));
    }
    assert_ne!(buf[(7, 2)].fg, BG);
    assert_ne!(buf[(7, 2)].fg, INK);
}

#[test]
fn composer_targets_survive_resize_and_match_the_visible_picker() {
    let (mut app, _) = setup();
    for (w, h) in [
        (28, 9),
        (32, 12),
        (80, 24),
        (96, 24),
        (132, 42),
        (256, 80),
        (40, 12),
    ] {
        render(&mut app, w, h);
        for action in [Action::File, Action::Order, Action::Harness, Action::Voice] {
            let bounds = app.home.hits.iter().find(|(_, a)| *a == action).unwrap().0;
            assert_eq!(bounds.height, 3);
            assert!(bounds
                .positions()
                .all(|p| app.home.at(p.x, p.y) == Some(action)));
        }
        assert!(click(&mut app, Action::Order));
        render(&mut app, w, h);
        for i in 0..9 {
            let tile = app
                .home
                .hits
                .iter()
                .find(|(_, a)| *a == Action::Item(i))
                .unwrap()
                .0;
            assert!(tile
                .positions()
                .all(|p| app.home.at(p.x, p.y) == Some(Action::Item(i))));
        }
        assert!(click(&mut app, Action::Item(8)));
        assert_eq!(app.home.order, 8);
        render(&mut app, w, h);
        assert!(click(&mut app, Action::Harness));
        assert!(render(&mut app, w, h).contains("Model"));
        assert!(click(&mut app, Action::Item(2)));
        assert!(render(&mut app, w, h).contains("Model ID"));
        assert!(press(&mut app, K::Esc));
    }
}

#[test]
fn tools_can_stage_a_filtered_file_without_mouse_or_alt() {
    let (mut app, _) = setup();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note.md"), "local").unwrap();
    app.project_root = Some(dir.path().into());
    app.insert_str("draft");
    render(&mut app, 32, 9);
    for k in [K::F(5), K::Down, K::Enter] {
        assert!(press(&mut app, k));
    }
    assert!(app.home.menu == Menu::File);
    app.home.listing.take().unwrap().join().unwrap();
    app.home.suggestions = vec!["abc".into(), "note.md".into()];
    assert!(press(&mut app, K::Char('n')));
    assert!(press(&mut app, K::Down));
    assert_eq!(app.home.index, 2);
    assert!(render(&mut app, 32, 9).contains("note.md"));
    assert!(press(&mut app, K::Enter));
    complete_check(&mut app);
    assert!(app.home.file.is_some());
    assert_eq!(app.input, "draft");
}

#[test]
fn keyboard_toolbar_cycles_visible_tools_and_never_submits_a_draft() {
    let (mut app, client) = setup();
    let calls = client.calls.borrow().len();
    render(&mut app, 120, 40);
    for (key, tool) in [
        (K::Tab, Action::Order),
        (K::Right, Action::File),
        (K::Tab, Action::Harness),
        (K::Right, Action::Voice),
        (K::Tab, Action::Order),
        (K::BackTab, Action::Voice),
        (K::Left, Action::Harness),
    ] {
        assert!(press(&mut app, key));
        assert!(app.home.tool_focus == Some(tool));
    }
    assert!(press(&mut app, K::Enter));
    assert!(app.home.menu == Menu::Harness);
    assert!(alt(&mut app, 'h'));
    assert!(app.home.menu == Menu::Closed);
    app.insert_str("preserved");
    render(&mut app, 32, 9);
    assert!(press(&mut app, K::BackTab));
    assert!(app.home.tool_focus == Some(Action::Harness));
    assert!(press(&mut app, K::Home));
    assert!(press(&mut app, K::Char(' ')));
    assert!(app.home.menu == Menu::Orders);
    assert!(alt(&mut app, 'f'));
    assert!(app.home.menu == Menu::Closed);
    assert!(press(&mut app, K::Tab));
    assert!(press(&mut app, K::Esc));
    assert!(app.home.tool_focus.is_none());
    assert!(press(&mut app, K::F(5)));
    assert!(press(&mut app, K::Char('3')));
    assert!(app.home.menu == Menu::Harness);
    assert!(press(&mut app, K::Esc));
    assert_eq!(app.input, "preserved");
    assert_eq!(client.calls.borrow().len(), calls);
}

#[test]
fn order_setup_review_cancels_without_writes_or_switching_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let roster = home.join("familiars.toml");
    let original = "[[familiar]]\nid='other'\n[[familiar]]\nid='jev'\n";
    std::fs::write(&roster, original).unwrap();
    let (mut app, client) = setup();
    let before = client.calls.borrow().len();
    app.insert_str("draft");
    app.home.setup.start(Some(home.into()));
    assert!(press(&mut app, K::F(10)));
    let start = std::time::Instant::now();
    while app.home.setup.busy() {
        advance(&mut app);
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "setup hung for {:?}",
            start.elapsed()
        );
        std::thread::yield_now();
    }
    for (w, h) in [(28, 9), (32, 9), (40, 12), (80, 24), (96, 26), (256, 80)] {
        let screen = render(&mut app, w, h);
        assert!(screen.contains("Familiar Orders") && screen.contains("Choose"));
        assert!(app
            .home
            .hits
            .iter()
            .all(|(r, _)| r.right() <= w && r.bottom() <= h));
    }
    assert!(click(&mut app, Action::Assignment(0, 1)));
    press(&mut app, K::Down);
    press(&mut app, K::Left);
    press(&mut app, K::Enter);
    assert!(render(&mut app, 32, 9).contains("Review Orders"));
    press(&mut app, K::Esc);
    press(&mut app, K::Esc);
    assert_eq!(std::fs::read_to_string(roster).unwrap(), original);
    assert!(!home.join("orders.toml").exists());
    assert_eq!(app.input, "draft");
    assert_eq!(app.home.order, 0);
    assert_eq!(client.calls.borrow().len(), before);
}
