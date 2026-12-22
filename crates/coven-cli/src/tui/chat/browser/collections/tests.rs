use super::*;
use ratatui::{buffer::Buffer, style::Color};

fn fixture(ids: &[&str]) -> Snapshot {
    let mut data = Snapshot::default();
    data.tabs[0] = ids
        .iter()
        .map(|&s| Record {
            id: s.into(),
            title: "hiya".into(),
            status: "Running".into(),
            byline: "Claude Code".into(),
            mark: "C".into(),
            subtitle: "Jev · Claude Code".into(),
            quote: ("Session summary", "Running".into()),
            link: Some((FAMILIARS, "jev".into())),
            meta: vec![
                ("Harness", "Claude Code".into()),
                ("Familiar", "Jev".into()),
                ("Session ID", s.into()),
            ],
            ..Default::default()
        })
        .collect();
    data.tabs[FAMILIARS].push(Record {
        id: "jev".into(),
        title: "Jev".into(),
        mark: "J".into(),
        byline: "Familiar".into(),
        status: "Active".into(),
        subtitle: "Revision 42 · 2 sessions".into(),
        quote: ("Recent work", "Review edge cases".into()),
        meta: vec![
            ("Root", "0123456789abcdef".repeat(5)),
            ("Revision", "42".into()),
            ("Last harness", "Claude Code".into()),
            ("Latest work", "Review edge cases".into()),
        ],
        link: ids.first().map(|id| (0, id.to_string())),
        ..Default::default()
    });
    data
}

fn draw(v: &mut Collections, w: u16, h: u16) -> Buffer {
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    let mut targets = Targets::default();
    catalog::render(v, 0.73, area, &mut buf, &mut targets);
    v.targets = targets;
    buf
}

#[test]
fn refresh_follows_ids_across_reorder_and_forgets_stale_rows() {
    let mut v = Collections::default();
    v.install(Some(fixture(&["a", "b"])));
    v.key(Down);
    v.key(Char('/'));
    v.paste("HiYa\r\n\u{202e} Jev");
    v.key(Enter);
    v.key(Down);
    assert_eq!(v.current().unwrap().id, "b");
    v.key(Right);
    assert_eq!(v.current().unwrap().id, "jev");
    v.key(Left);
    assert_eq!(v.cursor().query, "HiYa Jev");
    draw(&mut v, 132, 42);
    v.begin();
    assert!(v.current().is_none() && v.targets.hits.is_empty());
    v.key(Enter);
    assert!(v.review.is_none());
    v.install(Some(fixture(&["b", "a"])));
    v.key(Enter);
    assert_eq!(v.review.take().as_deref(), Some("b"));
    v.begin();
    v.install(None);
    assert!(v.current().is_none() && !v.has_back());
    assert!(v.data.errors.iter().all(Option::is_some));
}

#[test]
fn metadata_is_one_inset_with_full_values_in_focus() {
    let mut v = Collections::default();
    v.install(Some(fixture(&["a"])));
    v.key(Char('3'));
    let buf = draw(&mut v, 132, 42);
    let mut rows = Vec::new();
    for label in ["Root", "Revision", "Last harness", "Latest work"] {
        let (y, line) = buf
            .content
            .chunks(132)
            .enumerate()
            .find(|(_, row)| {
                let text: String = row[60..].iter().map(|c| c.symbol()).collect();
                text.contains(label) && text.contains('│') && !text.contains("Active")
            })
            .unwrap();
        let x = line
            .windows(label.len())
            .position(|s| s.iter().map(|c| c.symbol()).collect::<String>() == label)
            .unwrap();
        assert_eq!(line[x].bg, paint::METADATA);
        assert_eq!(line[x + 14].bg, line[x].bg);
        assert_eq!(line[x - 3].symbol(), "│");
        rows.push((x, y));
    }
    for pair in rows.windows(2) {
        assert_eq!((pair[0].0, pair[0].1 + 2), pair[1]);
    }
    let (x, y) = rows[0];
    assert_eq!(buf[((x - 3) as u16, (y - 1) as u16)].symbol(), "╭");
    assert_eq!(buf[((x - 3) as u16, (rows[3].1 + 1) as u16)].symbol(), "╰");
    v.key(F(8));
    let focus = draw(&mut v, 132, 42);
    let text: String = focus.content.iter().map(|c| c.symbol()).collect();
    assert_eq!(text.matches("abcdef").count(), 5);
}

#[test]
fn compact_layouts_and_pointer_targets_stay_inside_the_terminal() {
    let mut v = Collections::default();
    v.install(Some(fixture(&["a", "b"])));
    for (w, h) in [
        (32, 9),
        (32, 12),
        (39, 18),
        (48, 24),
        (80, 36),
        (92, 26),
        (132, 42),
        (205, 73),
    ] {
        for key in [
            Char('1'),
            Char('2'),
            Char('3'),
            Char('5'),
            Char('6'),
            Char('4'),
            Enter,
            Esc,
            F(8),
            F(8),
            Char('.'),
            Esc,
            F(1),
            Esc,
        ] {
            v.key(key);
            let mut b = draw(&mut v, w, h);
            assert!(v
                .targets
                .hits
                .iter()
                .all(|(r, _)| r.right() <= w && r.bottom() <= h));
            paint::adapt(
                &mut b,
                theme::TerminalMode::NoColor,
                theme::Appearance::Light,
            );
            assert!(b
                .content
                .iter()
                .all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
        }
    }
    let (r, _) = v
        .targets
        .hits
        .iter()
        .find(|(_, act)| matches!(act, Action::View(2)))
        .unwrap();
    v.mouse(MouseEvent {
        column: r.x,
        row: r.y,
        kind: MouseEventKind::Down(MouseButton::Left),
        modifiers: crossterm::event::KeyModifiers::NONE,
    });
    assert_eq!(v.page.tab, 2);
    v.key(F(4));
    assert!(!v.animating());
    v.key(F(4));
    assert!(v.animating());
    v.key(F(2));
    assert!(v.close);
}

#[test]
fn workspace_rail_reflows_without_moving_the_selection_or_narrowing_focus() {
    let mut v = Collections::default();
    v.install(Some(fixture(&["a", "b"])));
    v.key(Down);
    for (w, h, rail) in [
        (127, 32, false),
        (128, 31, false),
        (128, 32, true),
        (205, 73, true),
    ] {
        let buf = draw(&mut v, w, h);
        let text: String = buf.content.iter().map(|c| c.symbol()).collect();
        assert_eq!(text.contains("Workspace"), rail);
        assert_eq!(v.current().unwrap().id, "b");
        assert_eq!(
            v.targets.detail.unwrap().right(),
            if rail { w - 2 } else { w }
        );
        if rail {
            assert_eq!(buf[(0, h - 1)].bg, paint::RAIL);
            assert_eq!(buf[(23, 0)].symbol(), "╭");
            assert_eq!(buf[(w - 1, h - 1)].symbol(), "╯");
            assert!(text
                .chars()
                .take(usize::from(w) * 4)
                .any(|ch| matches!(ch, '\u{2800}'..='\u{28ff}')));
        }
    }
    v.key(F(6));
    let collapsed = draw(&mut v, 205, 73);
    assert_eq!(collapsed[(0, 0)].symbol(), "╭");
    assert_eq!(collapsed[(2, 1)].symbol(), "╭");
    assert_eq!(collapsed[(6, 3)].symbol(), "╯");
    assert_eq!(collapsed[(4, 2)].symbol(), "◫");
    assert_eq!(collapsed[(9, 2)].symbol(), "S");
    let key = v.mouse(MouseEvent {
        column: 3,
        row: 2,
        kind: MouseEventKind::Down(MouseButton::Left),
        modifiers: crossterm::event::KeyModifiers::NONE,
    });
    assert_eq!(key, Some(F(6)));
    v.key(key.unwrap());
    assert!(!v.collapsed);
    assert_eq!(v.current().unwrap().id, "b");
    v.key(F(8));
    let focused = draw(&mut v, 205, 73);
    assert_eq!(v.targets.detail.unwrap().width, 205);
    let root = focused
        .content
        .chunks(205)
        .find(|r| r[2].symbol() == "F" && r[3].symbol() == "a")
        .unwrap();
    assert_eq!(root[0].bg, paint::METADATA);
    assert_eq!(root[204].bg, paint::METADATA);
}

#[test]
fn connections_keep_search_and_selection_on_round_trip_and_refresh() {
    use crate::tui::chat::app::tests::test_session;
    let home = tempfile::tempdir().unwrap();
    let data = || {
        snapshot(
            home.path(),
            Some(vec![test_session("last", "codex", "Demo", "completed")]),
            None,
        )
    };
    let mut v = Collections::default();
    v.install(Some(data()));
    v.key(Char('2'));
    v.key(Char('/'));
    v.paste("OpenAI");
    v.key(Char('6'));
    assert_eq!(v.cursor().query, "OpenAI6");
    v.key(Backspace);
    v.key(Enter);
    assert_eq!(v.rows().len(), 1);
    assert_eq!(v.current().unwrap().id, "codex");
    v.key(Enter);
    for (w, h) in [(32, 9), (40, 12), (60, 18), (80, 24), (120, 40), (256, 80)] {
        let b = draw(&mut v, w, h);
        let text: String = b.content.iter().map(|c| c.symbol()).collect();
        assert!(
            text.contains("Connections") && text.contains("Codex"),
            "{w}x{h}"
        );
        assert!(!text.contains("Providers") && !text.contains("Accounts"));
        assert_eq!(
            text.matches('╭').count(),
            text.matches('╰').count(),
            "{w}x{h}"
        );
    }
    v.key(Right);
    assert_eq!(v.current().unwrap().id, "last");
    v.key(Left);
    assert!(v.page.review);
    assert_eq!(v.cursor().query, "OpenAI");
    v.begin();
    v.install(Some(data()));
    assert_eq!(v.current().unwrap().id, "codex");
    assert!(v.page.review);
    for (key, expected) in [
        ('3', FAMILIARS),
        ('4', CHATS),
        ('5', CONNECTIONS),
        ('6', CHATS),
    ] {
        v.key(Char(key));
        assert_eq!(v.page.tab, expected);
    }
    v.key(Tab);
    assert_eq!(v.page.tab, 0);
}

#[test]
fn menu_contains_only_visible_views_and_intercepts_background_clicks() {
    let mut v = Collections::default();
    v.install(Some(fixture(&["a", "b"])));
    for (w, h) in [(32, 9), (68, 24), (128, 32), (160, 48)] {
        v.key(Char('1'));
        v.key(Char('.'));
        v.key(Up);
        assert_eq!(v.menu_idx, CHATS);
        draw(&mut v, w, h);
        assert_eq!(v.targets.hits.len(), TABS.len() + 1);
        let outside = v.mouse(MouseEvent {
            column: 1,
            row: 1,
            kind: MouseEventKind::Down(MouseButton::Left),
            modifiers: crossterm::event::KeyModifiers::NONE,
        });
        assert_eq!(outside, Some(Esc));
        v.key(outside.unwrap());
        assert!(v.sheet == Sheet::None);
        assert_eq!(v.page.tab, 0);
        v.key(Char('.'));
        v.key(Up);
        v.key(Enter);
        assert_eq!(v.page.tab, CHATS);
        assert!(!v.close && !v.projects);
    }
}
