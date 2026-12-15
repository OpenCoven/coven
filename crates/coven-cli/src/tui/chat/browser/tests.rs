use super::*;
use ratatui::{backend::TestBackend, Terminal};

fn draw(b: &mut Browser, w: u16, h: u16) -> String {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| b.render(f, false)).unwrap();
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
    b.key(K::Char('1'));
    b.key(K::Char('/'));
    b.event(Event::Paste("Show Linux blockers".into()));
    b.key(K::Enter);
    assert_eq!(b.ids(), [1]);
    b.key(K::Enter);
    assert_eq!(b.tab(), Tab::Source);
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
fn cancelled_and_failed_generations_leave_the_last_page_intact() {
    let mut b = Browser::default();
    let (tx, rx) = std::sync::mpsc::channel();
    b.job = Some(rx);
    tx.send(Ok(Page {
        title: "Packing".into(),
        rows: vec![Row {
            label: "Tent".into(),
            detail: "Bring poles".into(),
            kind: Kind::Task,
        }],
    }))
    .unwrap();
    assert!(b.poll());
    b.key(K::Enter);
    assert!(draw(&mut b, 80, 24).contains("[x]  Tent"));
    let (tx, rx) = std::sync::mpsc::channel();
    b.job = Some(rx);
    b.key(K::Esc);
    assert!(tx.send(Err("late result")).is_err());
    let (tx, rx) = std::sync::mpsc::channel();
    b.job = Some(rx);
    tx.send(Err("Unavailable")).unwrap();
    assert!(b.poll());
    assert!(draw(&mut b, 120, 35).contains("[x]  Tent"));
    b.key(K::Char('u'));
    assert!(draw(&mut b, 80, 24).contains("[ ]  Tent"));
}
#[test]
fn all_pages_survive_resize_and_empty_lists() {
    let mut b = Browser::default();
    for (tab, _) in TABS {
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
                assert!(text.contains("coven://"))
            }
            if tab == Tab::Release && w >= 80 {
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
    assert!(b.sessions.is_empty());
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
        .find(|(_, hit)| matches!(hit, Hit::Key(K::Char('2'))))
        .unwrap();
    b.event(Event::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rect.x,
        row: rect.y,
        modifiers: crossterm::event::KeyModifiers::NONE,
    }));
    assert_eq!(b.tab(), Tab::Compare);
    b.key(K::BackTab);
    assert_eq!(b.tab(), Tab::Release);
}

#[test]
fn browser_paints_the_canvas_and_chrome_using_theme_tokens() {
    use crate::theme::{ratatui_color, PRIMARY, SURFACE, SURFACE_STRONG};
    let mut b = Browser::default();
    let mut terminal = Terminal::new(TestBackend::new(120, 35)).unwrap();
    terminal.draw(|frame| b.render(frame, false)).unwrap();
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer[(119, 12)].bg, ratatui_color(SURFACE));
    assert_eq!(buffer[(119, 0)].bg, ratatui_color(SURFACE_STRONG));
    assert_eq!(buffer[(11, 0)].bg, ratatui_color(PRIMARY));
    assert!(buffer[(11, 0)]
        .modifier
        .contains(ratatui::style::Modifier::UNDERLINED));
}

#[test]
fn github_picker_is_idle_until_explicit_open() {
    let mut b = Browser::default();
    assert_eq!(b.tab(), Tab::GitHub);
    assert!(draw(&mut b, 80, 24).contains("Organization/Repo"));
    b.key(K::Down);
    assert_eq!(b.project_url(), "https://github.com/zed-industries/gpui");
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
