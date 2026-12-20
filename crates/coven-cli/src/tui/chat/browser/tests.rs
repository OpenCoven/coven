use super::*;
use ratatui::{backend::TestBackend, Terminal};

fn draw(b: &mut Browser, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| b.render(f, false, false)).unwrap();
    t.backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}

#[test]
fn sample_history_filters_and_undo_keep_evidence_separate() {
    let mut b = Browser::default();
    b.key(K::Char('9'));
    b.key(K::Char('/'));
    b.event(Event::Paste("Show Linux blockers".into()));
    b.key(K::Enter);
    assert_eq!(b.ids(), [1]);
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Evidence);
    b.key(K::Left);
    assert_eq!(b.ids(), [1]);
    b.key(K::Right);
    assert_eq!(b.state.pos.index, 1);
    b.key(K::Char('t'));
    b.key(K::Enter);
    assert!(b.state.checked[1]);
    assert!(!CHECKS[b.state.pos.index].passed);
    b.key(K::Char('u'));
    assert!(!b.state.checked[1]);
    b.command("macOS failed");
    assert!(b.ids().is_empty());
    b.key(K::Enter);
    assert!(draw(&mut b, 80, 24).contains("No matching checks"));
    b.key(K::Char('a'));
    assert_eq!(b.ids().len(), 8);
}
#[test]
fn retired_creation_keys_cannot_replace_an_existing_page() {
    let mut b = Browser::default();
    b.accept(
        Document::new(Page {
            title: "Packing".into(),
            rows: vec![Row {
                id: "tent".into(),
                label: "Tent".into(),
                detail: "Bring poles".into(),
                kind: Kind::Task,
            }],
        }),
        false,
        "",
    );
    b.key(K::Enter);
    assert!(draw(&mut b, 80, 24).contains("[x]  Tent"));
    for key in ['g', '+', 'e', 'x'] {
        b.key(K::Char(key));
        assert!(!b.busy() && b.mode.is_none() && b.review.is_none());
    }
    b.key(K::Char('.'));
    assert!(!draw(&mut b, 80, 24).contains("Generate"));
    b.key(K::Esc);
    assert!(draw(&mut b, 120, 35).contains("[x]  Tent"));
    b.key(K::Char('u'));
    assert!(draw(&mut b, 80, 24).contains("[ ]  Tent"));
}
#[test]
fn all_pages_survive_resize_and_empty_lists() {
    let mut b = Browser::default();
    for (tab, _) in TABS {
        b.state.pos.sample = true;
        b.go(tab);
        for (w, h) in [
            (12, 6),
            (32, 12),
            (40, 15),
            (54, 20),
            (80, 24),
            (106, 24),
            (120, 35),
            (160, 45),
        ] {
            let text = draw(&mut b, w, h);
            if w >= 32 {
                if tab == Tab::Sessions {
                    assert!(
                        text.contains("Sessions") && text.contains(".  Menu"),
                        "{text}"
                    );
                    assert!(!text.contains("F2  Chat"), "{text}");
                } else {
                    assert!(
                        text.contains("F2 Chat") && text.contains(". Menu"),
                        "{text}"
                    );
                }
            }
            if tab == Tab::Overview && w >= 80 {
                assert!(text.contains("SAMPLE"));
                assert!(text.contains("Session recovery"));
                assert!(text.contains("6 / 8 passed"));
            }
            b.key(K::Down);
            b.key(K::Up);
        }
    }
}
#[test]
fn sessions_and_reader_fail_closed() {
    let mut b = Browser::default();
    b.submit(Mode::Address, "http://127.0.0.1/");
    assert!(!b.busy());
    assert_eq!(b.tab(), Tab::GitHub);
    b.go(Tab::Sessions);
    b.load_sessions(None);
    assert!(b.collections.data.tabs[0].is_empty());
    assert!(b.notice.contains("unavailable"));
    b.start(Mode::Find);
    b.event(Event::Paste("a\x1b\r\n\u{202e}b".into()));
    assert_eq!(b.input, "ab");
    b.key(K::Esc);
    assert!(!b.busy());
}

#[test]
fn imported_text_is_not_an_editable_local_prompt() {
    let mut b = Browser::default();
    b.import_reply(Some("# Week\n- [x] Call mom\n- 70% Done"));
    assert_eq!(b.tab(), Tab::Page);
    let screen = draw(&mut b, 80, 24);
    assert!(screen.contains("[ ]  Call mom"));
    assert!(screen.contains("70%"));
    b.key(K::Char('e'));
    assert!(b.mode.is_none());
    assert!(b.notice.contains("Revise in chat"));
    b.key(K::Char('u'));
    assert!(b.state.generated.is_none());
}

#[test]
fn mouse_tab_and_keyboard_selection_agree() {
    let mut b = Browser::default();
    draw(&mut b, 80, 24);
    let (rect, _) = b
        .hits
        .iter()
        .find(|(_, hit)| matches!(hit, Hit::Key(K::Char('.'))))
        .unwrap();
    b.event(Event::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert_eq!(b.palette, Some(0));
    b.key(K::Down);
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Overview);
    b.key(K::Tab);
    assert_eq!(b.tab(), Tab::Changes);
    b.key(K::BackTab);
    assert_eq!(b.tab(), Tab::Overview);
}

#[test]
fn browser_paints_the_canvas_and_chrome_using_theme_tokens() {
    use crate::theme::{ratatui_color, PRIMARY_STRONG};
    use crate::tui::chat::ambient::Surface;
    let mut b = Browser::default();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    terminal
        .draw(|frame| b.render(frame, false, false))
        .unwrap();
    let buffer = terminal.backend().buffer();
    for x in [0, 119] {
        let edge = buffer[(x, 12)].bg;
        assert_eq!(
            edge == ratatui::style::Color::Reset,
            crate::theme::mode() == crate::theme::TerminalMode::NoColor
        );
    }
    assert_eq!(buffer[(119, 1)].bg, Surface::Ground.color());
    assert_eq!(buffer[(119, 0)].bg, Surface::Card.color());
    assert_eq!(buffer[(2, 0)].fg, ratatui_color(PRIMARY_STRONG));
    assert!(buffer[(2, 0)]
        .modifier
        .contains(ratatui::style::Modifier::BOLD));
    let frame = draw(&mut b, 120, 35);
    assert!(!frame.contains("1 Overview") && !frame.contains("7 Sessions"));
    assert!(frame.contains("/ Search") && frame.contains("F2 Chat"));
}

#[test]
fn picker_tracks_chat_surfaces_and_hit_areas_across_widths() {
    use crate::tui::chat::ambient::Surface;
    let mut b = Browser::default();
    b.ambient.background.hide_art = true;
    for (w, h) in [
        (12, 6),
        (17, 8),
        (31, 12),
        (32, 12),
        (40, 13),
        (79, 24),
        (180, 57),
        (241, 64),
    ] {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| b.render(f, false, false)).unwrap();
        let buf = t.backend().buffer();
        let field_height = if h >= 12 { 3 } else { 1 };
        for x in 0..w {
            assert_eq!(buf[(x, 0)].bg, Surface::Card.color());
            assert_eq!(buf[(x, 1)].bg, Surface::Ground.color());
            assert_eq!(buf[(x, h - 1)].bg, Surface::Ground.color());
            for y in h - 1 - field_height..h - 1 {
                assert_eq!(buf[(x, y)].bg, Surface::Card.color());
            }
        }
        let (selected, _) = b
            .hits
            .iter()
            .find(|(_, hit)| matches!(hit, Hit::Row(0)))
            .unwrap();
        assert_eq!(selected.width, w);
        for x in 0..w {
            assert_eq!(buf[(x, selected.y)].bg, Surface::Selection.color());
        }
        assert!(b
            .hits
            .iter()
            .any(|(r, hit)| matches!(hit, Hit::Key(K::Char('/')))
                && r.width == w
                && r.bottom() == h - 1));
        assert!(b
            .hits
            .iter()
            .any(|(_, hit)| matches!(hit, Hit::Key(K::F(2)))));
        b.key(K::Char('/'));
        b.event(Event::Paste("日".repeat(160)));
        t.draw(|f| b.render(f, false, false)).unwrap();
        let cursor = t.get_cursor_position().unwrap();
        assert!(cursor.x < w && cursor.y == h - 1 - field_height + field_height / 2);
        b.key(K::Esc);
        b.notice.clear();
    }
}

#[test]
fn github_picker_is_idle_until_explicit_open() {
    let mut b = Browser::default();
    assert_eq!(b.tab(), Tab::GitHub);
    let frame = draw(&mut b, 80, 24);
    assert!(frame.contains("owner/repo") && frame.contains("OpenCoven projects"));
    assert!(!frame.contains("gpui") && !frame.contains("ratatui"));
    assert!((0..b.project_view.choice_count()).all(|i| b
        .project_view
        .name(i)
        .unwrap()
        .starts_with("OpenCoven/")));
    b.key(K::Down);
    assert_eq!(b.project_url(), "https://github.com/OpenCoven/coven-code");
    b.key(K::End);
    b.key(K::Home);
    assert_eq!(b.project_url(), "https://github.com/OpenCoven/coven");
    b.key(K::Char('O'));
    b.event(Event::Paste("a/b/../../".into()));
    b.key(K::Enter);
    assert!(b.notice.contains("Organization/Repo"));
    assert!(!b.busy());
    b.key(K::Char('6'));
    assert_eq!(b.tab(), Tab::Docs);
    b.key(K::Char('0'));
    assert_eq!(b.tab(), Tab::GitHub);
    assert!(!b.busy());
}

#[test]
fn current_repository_and_search_results_never_mix() {
    let mut b = Browser::default();
    b.project_view.origin = Some("example/widget".into());
    for (width, height) in [(32, 12), (86, 45), (185, 62)] {
        let frame = draw(&mut b, width, height);
        assert!(frame.contains("Current repository") && frame.contains("› example/widget"));
        assert!(!frame.contains("OpenCoven/"));
        b.key(K::End);
        assert_eq!(b.project_url(), "https://github.com/example/widget");
    }
    b.event(Event::Paste("rust-lang/rust".into()));
    assert!(draw(&mut b, 86, 45).contains("/  rust-lang/rust"));
    assert!(!b.busy());
    b.key(K::Esc);
    let (tx, rx) = std::sync::mpsc::channel();
    b.project_view.search = Some(rx);
    tx.send(Ok((0..10).map(|i| format!("other/test{i}")).collect()))
        .unwrap();
    assert!(b.poll());
    b.key(K::End);
    let frame = draw(&mut b, 32, 12);
    assert!(!frame.contains("example/widget") && frame.contains("› other/test9"));
    b.key(K::Esc);
    assert_eq!(b.project_url(), "https://github.com/example/widget");
    let (tx, rx) = std::sync::mpsc::channel();
    b.project_view.search = Some(rx);
    b.key(K::Esc);
    assert!(tx.send(Ok(vec!["other/late".into()])).is_err());
    assert!(!b.busy());
}

#[test]
fn library_and_picker_survive_narrow_terminals_without_io() {
    let mut b = Browser::default();
    for (w, h) in [(32, 12), (80, 24), (110, 29), (228, 70)] {
        b.key(K::Char('b'));
        assert!(draw(&mut b, w, h).contains("GitHub library"));
        b.key(K::Enter);
        assert!(!b.busy());
        b.key(K::Esc);
        assert!(draw(&mut b, w, h).contains("OpenCoven projects"));
    }
    b.key(K::Char('x'));
    assert!(b.review.is_none());
    assert!(!b.busy());
}

#[test]
#[ignore = "reads a public GitHub file over HTTPS and measures local rendering"]
fn live_github_navigation_and_review() {
    use std::time::{Duration, Instant};
    const URL: &str = "https://github.com/OpenCoven/coven/blob/main/crates/coven-cli/Cargo.toml#L2";
    fn await_file(b: &mut Browser) {
        let started = Instant::now();
        assert!(b.busy());
        while b.busy() && started.elapsed() < Duration::from_secs(40) {
            if !b.poll() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            !b.needs_poll(),
            "source still pending after {:?}",
            started.elapsed()
        );
        assert_eq!(b.tab(), Tab::GitHub);
        assert!(b.github.numbered(), "{}", b.notice);
        assert_eq!(b.github.reader().index(), 1);
        assert_eq!(b.project_url(), URL);
    }
    let mut b = Browser::default();
    b.project_input(URL);
    await_file(&mut b);
    let excerpt = coven_workspace::page::Excerpt::capture(&b.github, None).unwrap();
    for key in ['x', 'g', '+'] {
        b.key(K::Char(key));
        assert!(b.review.is_none() && b.mode.is_none() && !b.busy());
    }
    // The root shortcut opens the repository reader and drops the HTML
    // history. Returning to the excerpt now requires a fresh download.
    assert!(b.reading_repo());
    assert!(b.github.current().is_none());
    assert!(!draw(&mut b, 140, 40).contains("Create page"));
    let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
    term.draw(|f| b.render(f, false, false)).unwrap();
    let start = Instant::now();
    for i in 0..200 {
        b.key(if i % 80 < 40 { K::Down } else { K::Up });
        term.draw(|f| b.render(f, false, false)).unwrap();
    }
    println!(
        "200 local key events + 140x40 frames in {:?}",
        start.elapsed()
    );
    assert!(!b.busy());

    // Previously saved excerpts still support read-only navigation.
    let mut doc = Document::new(coven_workspace::page::from_reply("- one\n- two").unwrap());
    doc.source = Some(selection::Source {
        excerpt,
        purpose: coven_workspace::page::Purpose::Explain,
        offline: false,
    });
    b.accept(doc, false, "");
    assert!(b.source().is_some());
    b.key(K::Char('o'));
    for ch in "example/sources".chars() {
        b.key(K::Char(ch));
    }
    assert_eq!(b.input, "example/sources");
    assert!(b.review.is_none() && !b.busy());
    b.key(K::Esc);
    b.key(K::Char('x'));
    assert!(b.review.is_some());
    b.key(K::Char('s'));
    assert!(b.review.is_none());
    await_file(&mut b);

    // Without leaving the reader, reopening this exact URL must still
    // hit the cache and finish in a single poll.
    b.project_input(URL);
    assert!(b.poll());
    assert!(!b.needs_poll());
    assert_eq!(b.project_url(), URL);
}

#[test]
fn component_links_disclosures_and_atomic_import() {
    let mut b = Browser::default();
    let page = serde_json::json!({"version":1,"page":{"title":"Guide","rows":[
        {"id":"jump","label":"Read details","detail":"section","kind":"link"},
        {"id":"rust","label":"lib.rs","detail":"let s = 4;","kind":"code"},
        {"id":"section","label":"Design","detail":"Scoped text","kind":"group"},
        {"id":"table","label":"Files","detail":"Name|State\n例|Open","kind":"table"}
    ]}});
    b.import_reply(Some(&page.to_string()));
    b.key(K::Enter);
    assert_eq!(b.state.pos.index, 2);
    assert!(draw(&mut b, 110, 32).contains("Enter to expand"));
    b.key(K::Enter);
    b.import_reply(Some("{\"version\":99}"));
    assert!(draw(&mut b, 110, 32).contains("Scoped text"));
    b.key(K::Down);
    for (w, h) in [(32, 12), (60, 18), (88, 24), (160, 36)] {
        assert!(draw(&mut b, w, h).contains("例"));
    }
    b.key(K::Left);
    assert_eq!(b.state.pos.index, 0);
}

#[test]
fn reviewing_files_and_hunks_never_toggles_a_sample_or_submits_a_command() {
    let mut b = Browser::default();
    let row = |label: &str, kind| Row {
        id: label.into(),
        kind,
        label: label.into(),
        detail: "@@ section one\n+abc\n@@ section two\n-def".into(),
    };
    b.panel.data = Some(session::Review {
        session: super::super::app::tests::test_session("s", "codex", "Live", "running"),
        edits: vec![],
        runs: vec![],
        links: Default::default(),
        title: "Live".into(),
        summary: "codex".into(),
        pages: [
            vec![row("changes", Kind::Tree)],
            vec![
                row("first", Kind::Diff),
                row("Decision", Kind::Card),
                row("second", Kind::Diff),
            ],
            vec![],
            vec![],
        ],
        target: None,
        completed: None,
    });
    b.go(Tab::Overview);
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Changes);
    for (w, h) in [(32, 12), (54, 16), (80, 24), (120, 30), (220, 54)] {
        assert!(!draw(&mut b, w, h).contains("SAMPLE"));
    }
    b.key(K::Char(']'));
    let first = draw(&mut b, 96, 24);
    assert!(first.contains("+abc") && !first.contains("-def"));
    b.key(K::Char(']'));
    let second = draw(&mut b, 96, 24);
    assert!(!second.contains("+abc") && second.contains("-def"));
    b.key(K::Char('n'));
    assert_eq!((b.state.pos.index, b.hunk), (2, 0));
    b.key(K::Char('p'));
    assert_eq!(b.state.pos.index, 0);
    b.key(K::Left);
    assert_eq!(b.tab(), Tab::Overview);
    b.key(K::Char('t'));
    assert_eq!(b.tab(), Tab::Overview);
    assert!(!b.busy() && b.mode.is_none());
}

#[test]
fn menu_routes_and_snapshot_caches_are_scoped_to_visible_content() {
    let mut b = Browser::default();
    b.key(K::Char('.'));
    for (w, h) in [(32, 12), (80, 20), (150, 44)] {
        assert!(draw(&mut b, w, h).contains("Go to"));
    }
    b.key(K::Down);
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Overview);
    assert!(!b.busy());
    b.import_reply(Some("- Entry: Original"));
    assert!(draw(&mut b, 96, 24).contains("Original"));
    b.state.generated.as_mut().unwrap().page.rows[0].detail = "Updated".into();
    let changed = draw(&mut b, 96, 24);
    assert!(changed.contains("Updated") && !changed.contains("Original"));
    b.key(K::Char('.'));
    b.key(K::Char('l'));
    assert!(draw(&mut b, 60, 18).contains("Draft"));
    b.key(K::Esc);
    assert!(draw(&mut b, 96, 24).contains("Updated"));
}

#[test]
fn diff_history_respects_content_size_scroll_and_context() {
    let mut b = Browser::default();
    let rows = (0..14)
        .map(|i| Row {
            id: i.to_string(),
            label: format!("src/{i}.rs"),
            kind: Kind::Diff,
            detail: format!("@@ -1 +1 @@\n+start{i}\n{}\n+end{i}", "+line\n".repeat(30)),
        })
        .collect();
    b.accept(
        Document::new(Page {
            title: "Diffs".into(),
            rows,
        }),
        false,
        "",
    );
    for i in 0..14 {
        assert!(draw(&mut b, 96, 24).contains(&format!("+start{i}")));
        assert!(b.component_layout.len() <= 10);
        if i < 13 {
            b.key(K::Down);
        }
    }
    b.scroll = u16::MAX;
    assert!(draw(&mut b, 96, 24).contains("+end13"));
    b.key(K::Up);
    b.key(K::Down);
    assert!(draw(&mut b, 96, 24).contains("+start13"));
    b.state.generated.as_mut().unwrap().page.rows[13].detail = "+replacement 雨".into();
    for width in [96, 61, 153, 96] {
        let contents = draw(&mut b, width, 24);
        assert!(contents.contains("+replacement 雨") && !contents.contains("+start13"));
    }
    b.reset_review();
    assert!(b.component_layout.is_empty());
}

#[test]
#[ignore = "manual component latency measurement"]
fn measure_review_paint() {
    use std::time::Instant;
    let mut b = Browser::default();
    let page = Page {
        title: "Timing".into(),
        rows: (0..8)
            .map(|i| Row {
                id: i.to_string(),
                kind: Kind::Diff,
                label: format!("src/part-{i}.rs"),
                detail: (0..16)
                    .map(|j| format!("@@ -{j},1 +{j},1 @@\n-old {i}\n+new {i}\n"))
                    .collect(),
            })
            .collect(),
    };
    b.accept(Document::new(page), false, "");
    for (width, height) in [(40, 14), (80, 24), (140, 40), (228, 70)] {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| b.render(f, false, false)).unwrap();
        let mut timings = vec![];
        // Split the slowest frame into dispatch, drawing and backend work.
        // These wall times include scheduling delays. Do not gate CI on them.
        let mut slowest = None;
        let mut peak = std::time::Duration::ZERO;
        for i in 0..200 {
            let start = Instant::now();
            b.key(match i % 16 {
                0..7 => K::Down,
                7 => K::Char(']'),
                8..15 => K::Up,
                _ => K::Char(']'),
            });
            let dispatch = start.elapsed();
            let mut painted = dispatch;
            term.draw(|f| {
                b.render(f, false, false);
                painted = start.elapsed();
            })
            .unwrap();
            let elapsed = start.elapsed();
            if elapsed > peak {
                peak = elapsed;
                slowest = Some((
                    i,
                    dispatch,
                    painted - dispatch,
                    elapsed - painted,
                    std::time::SystemTime::now(),
                ));
            }
            timings.push(elapsed);
        }
        timings.sort();
        println!(
            "{width}x{height} 200 navigation + draw p50 {:?} p95 {:?} max {:?}",
            timings[99], timings[189], timings[199]
        );
        let (frame, dispatch, render, backend, end) = slowest.unwrap();
        println!("slowest frame {frame} dispatch {dispatch:?} render {render:?} backend {backend:?} end_us {}", end.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_micros());
        assert!(!b.busy());
    }
}

#[test]
fn collection_review_uses_the_selected_daemon_id_without_attaching() {
    use crate::tui::chat::app::tests::test_session;
    let mut b = Browser::default();
    b.go(Tab::Sessions);
    let home = tempfile::tempdir().unwrap();
    b.load_sessions(Some(collections::snapshot(
        home.path(),
        Some(vec![
            test_session("first", "codex", "hiya", "killed"),
            test_session("second", "codex", "hiya", "running"),
        ]),
        None,
    )));
    b.key(K::Down);
    let id = b.collections.data.tabs[0][1].id.clone();
    assert!(draw(&mut b, 132, 42).contains("hiya"));
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Overview);
    assert_eq!(b.panel.selection.as_ref().unwrap().id, id);
    assert!(b.draft.is_none() && b.panel.grant.is_none());
    b.key(K::Esc);
    assert_eq!(b.tab(), Tab::Sessions);
    b.key(K::Char('0'));
    assert_eq!(b.tab(), Tab::GitHub);
}

#[test]
fn project_chats_group_turns_in_this_directory_and_open_read_only() {
    use crate::tui::chat::app::tests::test_session;
    let mut b = Browser::default();
    b.go(Tab::Sessions);
    let home = tempfile::tempdir().unwrap();
    let mut first = test_session("one", "codex", "parent", "completed");
    first.conversation_id = Some("thread".into());
    let mut later = first.clone();
    later.id = "two".into();
    later.updated_at = "2026-06-01T00:00:00Z".into();
    let mut foreign = test_session("other", "codex", "outside", "completed");
    foreign.project_root = "/tmp/project/child".into();
    b.load_sessions(Some(collections::snapshot(
        home.path(),
        Some(vec![first, later, foreign]),
        Some(std::path::Path::new("/tmp/project")),
    )));
    b.key(K::Char('6'));
    let frame = draw(&mut b, 132, 42);
    assert!(
        frame.contains("Project chats")
            && frame.contains("2 sessions")
            && !frame.contains("outside"),
        "{frame}"
    );
    b.key(K::Enter);
    let (record, n) = b.read_chat.take().unwrap();
    assert_eq!(record.id, "two");
    assert_eq!(n, 2);
    assert!(b.draft.is_none() && b.panel.grant.is_none());
    b.key(K::Tab);
    assert!(draw(&mut b, 132, 42).contains("outside"));
}
