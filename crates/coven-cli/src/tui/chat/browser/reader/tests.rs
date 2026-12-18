use super::*;
use ratatui::{backend::TestBackend, Terminal};
fn sample() -> Reader {
    let mut a = Reader::new("OpenCoven/coven".parse().unwrap());
    a.rev = "a".repeat(40);
    a.loaded = [true; 5];
    for f in ["README.md", "src/lib.rs"] {
        a.paths.push((f.into(), "b".repeat(40)));
        a.docs.insert(
            f.into(),
            Doc {
                lines: vec![
                    "fn foo() {}".into(),
                    "test".into(),
                    "fn foo_bar() {}".into(),
                ],
                ..Default::default()
            },
        );
    }
    a.open("src/lib.rs".into());
    a.lists[1].push(Item {
        id: "22".into(),
        title: "Review".into(),
        body: "Closes #12".into(),
        ..Default::default()
    });
    a.lists[2].push(Item {
        id: "12".into(),
        title: "Report".into(),
        ..Default::default()
    });
    a.lists[3].push(Item {
        id: "c".repeat(40),
        title: "Fix".into(),
        ..Default::default()
    });
    a.source = Some((1, a.lists[1][0].clone()));
    a.changed.push(File {
        name: "src/lib.rs".into(),
        patch: "@@ -2,2 +3,3 @@\n one\n-two\n+2\n+3\n@@ -30 +9 @@\n-four\n+4".into(),
        add: 3,
        del: 2,
        ..Default::default()
    });
    a.reparse();
    a
}
fn keys(a: &mut Reader, s: &str) {
    for c in s.chars() {
        a.key(if c == '\n' { K::Enter } else { K::Char(c) });
    }
}
#[test]
fn preserves_position_and_search() {
    let mut a = sample();
    keys(&mut a, ":2\nrr");
    assert!(a.link().ends_with("src/lib.rs#L2"));
    keys(&mut a, "/foo\nn");
    assert!(a.link().ends_with("#L3"));
    keys(&mut a, "N");
    assert!(a.link().ends_with("#L1"));
    keys(&mut a, "@bar\n");
    assert!(a.link().ends_with("#L3"));
}
#[test]
fn normalized_and_numbered() {
    let a = sample();
    assert_eq!(a.rows.len(), 6);
    assert!(a.rows[3].left.is_none());
    assert_eq!(a.rows[3].right.as_ref().unwrap().0, 5);
    assert_eq!(a.rows[5].left.as_ref().unwrap().0, 30);
    assert_eq!(a.rows[5].right.as_ref().unwrap().0, 9);
}
#[test]
fn omitted_and_partial() {
    let mut f = File::default();
    assert!(diff::parse(&f)[0].label.contains("No text"));
    f.patch = "@@ -1 +1 @@\n+added".into();
    assert!(diff::parse(&f)[0].label.contains("Partial"));
}
#[test]
fn stale_reply_cannot_replace_current_view() {
    let mut a = sample();
    a.seq[0] = 2;
    a.tx.send((0, 1, Err("late".into()))).unwrap();
    a.poll();
    assert!(a.errors[0].is_empty());
}
#[test]
fn labels_and_links() {
    let mut a = sample();
    keys(&mut a, "2g\n");
    assert_eq!(a.tab, 2);
    assert!(a.link().ends_with("/issues/12"));
    assert!(!mentions(&a.lists[1][0], "1"));
    keys(&mut a, "4");
    assert!(a.link().contains("/commit/"));
}
#[test]
fn navigation_and_filter() {
    let mut a = sample();
    keys(&mut a, "5n");
    assert_eq!(a.pane[4].scroll, 4);
    keys(&mut a, "p");
    assert_eq!(a.pane[4].scroll, 0);
    keys(&mut a, "/lib\n");
    assert_eq!(a.selected(4), Some(0));
    keys(&mut a, "2/Review\n");
    assert_eq!(a.detail().unwrap().id, "22")
}
#[test]
fn terminal_path() {
    assert_eq!(encode("lib/a b#?.rs"), "lib/a%20b%23%3F.rs");
}
#[test]
fn all_views_render_at_small_and_large_sizes() {
    let mut a = sample();
    for (w, h) in [
        (30, 8),
        (32, 9),
        (42, 10),
        (80, 24),
        (87, 24),
        (88, 24),
        (127, 35),
        (128, 35),
        (142, 40),
    ] {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        for t in 0..5 {
            a.tab = t;
            for focus in [false, true] {
                a.read = focus;
                for help in [true, false] {
                    a.help = help;
                    term.draw(|f| a.render(f)).unwrap();
                    if crate::theme::mode() != crate::theme::TerminalMode::NoColor {
                        assert!(term
                            .backend()
                            .buffer()
                            .content
                            .iter()
                            .all(|c| c.bg != ratatui::style::Color::Reset));
                    }
                }
            }
        }
    }
}

fn key(k: K) -> Event {
    Event::Key(k.into())
}

#[test]
fn reader_owns_local_keys_but_yields_to_chat_and_projects() {
    let mut b = super::super::Browser {
        open: true,
        repo_reader: Some(Box::new(sample())),
        ..Default::default()
    };
    b.event(key(K::Char('2')));
    assert_eq!(b.repo_reader.as_ref().unwrap().tab, 1);
    b.event(key(K::F(2)));
    assert!(!b.open);
    b.browse_projects();
    assert_eq!(b.repo_reader.as_ref().unwrap().tab, 1);
    b.event(key(K::Char('q')));
    assert!(b.open && b.repo_reader.is_none() && b.github.current().is_none());
    assert!(!b.needs_poll());
}

#[test]
fn loading_and_cancellation_are_scoped_to_the_reader() {
    let mut a = sample();
    a.busy[0] = true;
    let flag = a.cancelled[0].clone();
    let mut b = super::super::Browser {
        open: true,
        repo_reader: Some(Box::new(a)),
        ..Default::default()
    };
    assert!(b.needs_poll() && !b.busy());
    b.event(key(K::Char('q')));
    assert!(flag.load(Ordering::Relaxed));
    assert!(!b.needs_poll());
    let (_sender, rx) = mpsc::channel();
    b.project_view.search = Some(rx);
    b.event(key(K::F(2)));
    assert!(!b.open && b.needs_poll());
}

#[test]
fn typing_pasting_and_late_list_results_stay_in_the_prompt() {
    let mut a = sample();
    a.event(key(K::Char('t')));
    a.event(Event::Paste("\x1b\nsrc/\u{202e}lib.rs".into()));
    assert_eq!(a.prompt.as_ref().unwrap().q, "src/lib.rs");
    a.event(key(K::Enter));
    assert_eq!(a.file, "src/lib.rs");
    keys(&mut a, "2/Review");
    a.tx.send((
        1,
        0,
        Ok(Data::List(
            1,
            vec![
                Item {
                    title: "Skip".into(),
                    ..Default::default()
                },
                Item {
                    title: "Review".into(),
                    ..Default::default()
                },
            ],
        )),
    ))
    .unwrap();
    assert!(a.poll());
    a.key(K::Enter);
    assert_eq!(a.detail().unwrap().title, "Review");
    keys(&mut a, "/missing\n");
    assert!(a.prompt.is_some());
    a.key(K::Esc);
    assert_eq!(a.pane[1].filter, "Review");
    assert_eq!(a.detail().unwrap().title, "Review");
}

#[test]
fn content_and_sidebar_restore_after_resize_and_clicks() {
    let mut a = sample();
    let mut term = Terminal::new(TestBackend::new(142, 36)).unwrap();
    term.draw(|f| a.render(f)).unwrap();
    let original = term.backend().buffer().clone();
    let click = |column, row| {
        Event::Mouse(crossterm::event::MouseEvent {
            column,
            row,
            kind: MouseEventKind::Down(MouseButton::Left),
            modifiers: crossterm::event::KeyModifiers::NONE,
        })
    };
    a.event(click(60, 4));
    assert_eq!(a.location().index, 2);
    a.event(click(10, 0));
    assert_eq!(a.tab, 1);
    a.key(K::Char('1'));
    a.key(K::Home);
    for (w, h) in [(32, 9), (180, 31), (80, 19), (142, 36)] {
        term.backend_mut().resize(w, h);
        term.draw(|f| a.render(f)).unwrap();
        assert_eq!(a.narrow, w < 88);
    }
    assert_eq!(term.backend().buffer(), &original);
}

#[test]
fn unselected_pr_never_falls_through_to_a_different_comparison() {
    let mut a = sample();
    keys(&mut a, "2");
    a.lists[1].clear();
    keys(&mut a, "d");
    assert_eq!(a.tab, 1);
    assert!(!a.busy());
    assert!(a.notice.contains("Select"));
}

#[test]
fn reading_mode_keeps_line_numbers_and_raw_markdown_available() {
    let mut a = sample();
    keys(&mut a, "r");
    let d = a.docs.get_mut("README.md").unwrap();
    d.lines = vec![
        "# Hello".into(),
        "[![Build](badge.svg)](build)".into(),
        "| [Guide](docs) | CLI |".into(),
    ];
    d.markdown = true;
    let mut term = Terminal::new(TestBackend::new(80, 24)).unwrap();
    let mut draw = |reader: &mut Reader| {
        term.draw(|f| reader.render(f)).unwrap();
        term.backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>()
    };
    let preview = draw(&mut a);
    assert!(
        preview.contains("Build") && !preview.contains("badge.svg") && preview.contains("Guide")
    );
    keys(&mut a, ":2\nm");
    let raw = draw(&mut a);
    assert!(raw.contains("badge.svg") && raw.contains("Ln 2 / 3"));
    assert!(a.link().ends_with("#L2"));
}

fn screen(a: &mut Reader, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| a.render(f)).unwrap();
    term.backend()
        .buffer()
        .content
        .chunks(width as usize)
        .map(|line| line.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn shortcut_sheet_is_scoped_scrollable_and_modal() {
    let mut a = sample();
    keys(&mut a, "5?");
    let help = screen(&mut a, 62, 28);
    assert!(help.contains("Prev / next hunk") && help.contains("Open on GitHub"));
    assert!(!help.contains("Markdown"));
    let compact = screen(&mut a, 32, 9);
    assert!(compact.contains("Scroll"));
    a.key(K::End);
    let last = screen(&mut a, 32, 9);
    assert!(last.contains("Return to chat"));
    assert_eq!(a.pane[4].scroll, 0);
    a.key(K::Home);
    assert_eq!(compact, screen(&mut a, 32, 9));
    a.key(K::Esc);
    assert!(!a.help);
    keys(&mut a, "3?");
    let issue = screen(&mut a, 64, 30);
    assert!(issue.contains("Related items") && !issue.contains("View diff"));
    assert!(!issue.contains("Prev / next hunk"));
}

#[test]
fn reading_preserves_markup_context_and_end_on_resize() {
    let mut a = sample();
    let item = &mut a.lists[2][0];
    item.state = "OPEN".into();
    item.body = format!("## Notes\n- Try `cargo test`\n- [x] Done\n- [ ] Pending\n> Quoted\n~~~rust\n  # raw\n~~~\n#123 reference\n{}Last paragraph",
        "Longer paragraph that wraps in a small terminal pane.\n".repeat(24));
    keys(&mut a, "3\n");
    let top = screen(&mut a, 64, 24);
    for needle in [
        "Issue #12",
        "OPEN",
        "• Try cargo test",
        "✓ Done",
        "☐ Pending",
        "│ Quoted",
        "│   # raw",
        "#123 reference",
        "0%",
    ] {
        assert!(top.contains(needle), "{needle}\n{top}");
    }
    assert_eq!(top.matches("Report").count(), 1);
    assert!(!top.contains("##") && !top.contains('`'));
    a.key(K::PageDown);
    let middle = screen(&mut a, 64, 24);
    assert!(middle.lines().nth(1).unwrap().contains("Report"));
    assert!(middle.contains("Esc List") && !middle.contains("loaded"));
    a.key(K::End);
    for width in [64, 32, 105] {
        let bottom = screen(&mut a, width, 18);
        assert!(
            bottom.contains("Last paragraph") && bottom.contains("·  End"),
            "{bottom}"
        );
    }
    a.key(K::Home);
    assert_eq!(screen(&mut a, 64, 24), top);
}

#[test]
fn unified_wrap_preserves_unicode_content_and_change_order() {
    use diff::Side;
    use unicode_width::UnicodeWidthStr;
    let mut a = sample();
    let long = "abc 界 e\u{301} 👩‍💻".repeat(8);
    a.changed[0].patch =
        format!("@@ -2,2 +3,3 @@ name\n-old\n-second\n+{long}\n+replacement\n+extra");
    a.reparse();
    keys(&mut a, "5");
    let text = screen(&mut a, 40, 24);
    assert!(text.contains("Unified") && text.contains('↳'));
    assert!(text.find("second").unwrap() < text.find("abc").unwrap());
    let mut recovered = String::new();
    for row in &a.patch.lines {
        if row.index == 1 && row.side == Side::Plus {
            let part = &long[row.start..row.end];
            assert!(part.width() <= 40 - a.patch.gutter());
            assert!(!part.starts_with('\u{301}'));
            recovered.push_str(part);
        }
    }
    assert_eq!(recovered, long);
    keys(&mut a, "s");
    assert_eq!(a.split_override, None);
    assert!(screen(&mut a, 142, 34).contains("Before"));
    keys(&mut a, &"l".repeat(40));
    assert!(a.patch.max_pan > 0);
    assert_eq!(a.pane[4].x, a.patch.max_pan);
    keys(&mut a, "s");
    assert!(screen(&mut a, 142, 34).contains("Unified"));
    assert_eq!(a.pane[4].x, 0);
}

#[test]
fn diff_keeps_hunk_across_breakpoints_and_clicks_both_directions() {
    let mut a = sample();
    keys(&mut a, "5");
    let small = screen(&mut a, 56, 24);
    let footer = small.lines().last().unwrap();
    let start = footer.find("p n Hunk").unwrap() as u16;
    for (col, key) in [(start, 'p'), (start + 2, 'n')] {
        assert!(matches!(a.target(col,23),Some(Target::Key(K::Char(c))) if c == key));
    }
    keys(&mut a, "n");
    for (w, mode) in [
        (73, "Unified"),
        (96, "Before"),
        (142, "After"),
        (32, "Unified"),
    ] {
        let text = screen(&mut a, w, 20);
        assert!(text.contains(mode) && text.contains("Hunk 2/2"), "{text}");
        assert_eq!(a.pane[4].scroll, a.patch.hunks[1]);
    }
    keys(&mut a, "p");
    assert_eq!(a.pane[4].scroll, 0);
    screen(&mut a, 73, 34);
    keys(&mut a, "s");
    assert!(screen(&mut a, 73, 34).contains("Before"));
    keys(&mut a, "s");
    assert!(screen(&mut a, 73, 34).contains("Unified"));
}

#[test]
fn single_file_reclaims_sidebar_but_file_list_remains_available() {
    let mut a = sample();
    keys(&mut a, "5");
    let full = screen(&mut a, 142, 35);
    assert!(!a.sidebar_visible());
    assert!(full.contains("File 1/1"));
    assert_eq!(a.patch.width, 142);
    a.key(K::Esc);
    assert!(screen(&mut a, 142, 35).contains("File 1/1"));
    assert!(a.sidebar_visible());
    a.key(K::Enter);
    a.changed.push(File {
        name: "other.rs".into(),
        ..Default::default()
    });
    assert!(screen(&mut a, 142, 35).contains("File 1/2"));
    assert!(a.sidebar_visible());
    keys(&mut a, "]");
    let empty = screen(&mut a, 142, 35);
    assert!(empty.contains("No text patch") && empty.contains("File 2/2"));
    assert!(a.patch.hunks.is_empty());
    keys(&mut a, "[");
    assert!(screen(&mut a, 142, 35).contains("Hunk 1/2"));
}

fn markdown_reader(body: &str) -> Reader {
    let mut a = sample();
    keys(&mut a, "r");
    let d = a.docs.get_mut("README.md").unwrap();
    d.markdown = true;
    d.lines = body.lines().map(str::to_owned).collect();
    a
}

#[test]
fn table_cells_reflow_with_alignment_and_original_source_numbers() {
    let mut a=markdown_reader("Name | Price | Locale\n:--- | ---: | :---:\n東京 | 42 | français\nA\\|B | 1 | longer value that wraps when narrow\n\nEnd");
    let wide = screen(&mut a, 80, 22);
    let row = |n| wide.lines().nth(n).unwrap();
    assert!(row(3).contains('┼') && row(5).contains("A|B"));
    // TestBackend includes the continuation cell of each wide glyph.
    let before = |s: &str, last: &str| s.split_once(last).unwrap().0.chars().count();
    assert_eq!(before(row(2), "│ Price") + 7, before(row(4), "42") + 2);
    assert_eq!(before(row(4), "42") + 2, before(row(5), "1") + 1);
    keys(&mut a, ":4\n");
    let narrow = screen(&mut a, 32, 20);
    assert!(
        narrow.contains("Name  A|B") && narrow.contains("Price  1"),
        "{narrow}"
    );
    assert!(a.link().ends_with("#L4"));
    a.key(K::Down);
    assert!(a.link().ends_with("#L4"));
    a.key(K::Up);
    keys(&mut a, "m");
    let raw = screen(&mut a, 80, 22);
    assert!(raw.contains("A\\|B | 1") && raw.contains(":---:"));
    keys(&mut a, "m");
    assert!(screen(&mut a, 80, 22).contains("A|B"));
}

#[test]
fn fenced_copy_excludes_ui_and_preserves_indentation_and_markdown_literals() {
    let mut a = markdown_reader(
        "````rust\n  let x = \"<λ>\";\n\n```\n| a | b |\n| - | - |\n````\n~~~sh\necho ok\n~~~",
    );
    for w in [32, 58, 126] {
        let preview = screen(&mut a, w, 26);
        assert!(preview.contains("rust") && !preview.contains("┼"));
        assert_eq!(a.copies.len(), 2);
        assert_eq!(
            &*a.copies[0],
            "  let x = \"<λ>\";\n\n```\n| a | b |\n| - | - |"
        );
        assert_eq!(&*a.copies[1], "echo ok");
        let buttons = a
            .targets
            .iter()
            .filter_map(|(r, _)| match a.target(r.x, r.y) {
                Some(Target::Copy(n)) => Some(n),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(buttons, [0, 1]);
        assert!(a.copying.is_none());
    }
    keys(&mut a, "m");
    assert!(screen(&mut a, 58, 26).contains("````rust"));
    assert!(a.copies.is_empty());
    assert!(!a.targets.iter().any(|(_, t)| matches!(t, Target::Copy(_))));
}

#[test]
fn snippet_choices_follow_selection_filter_and_cancel_without_copy() {
    let mut a =
        markdown_reader("Run `one` and ``two `x`` now\nThen [`three`](docs) or `[four](url)`");
    let display = screen(&mut a, 80, 20);
    assert!(display.contains("Then three or [four](url)"));
    assert_eq!(a.copies.len(), 4);
    assert_eq!(a.focused.len(), 2);
    keys(&mut a, "ctwo");
    let prompt = screen(&mut a, 58, 16);
    assert!(prompt.contains("Copy snippet") && prompt.contains("2  two `x"));
    assert_eq!(a.choices(0, 1)[0].0, 1);
    assert!(!a.targets.iter().any(|(_, t)| matches!(t, Target::Copy(_))));
    a.key(K::Esc);
    assert!(a.copying.is_none());
    keys(&mut a, "j");
    screen(&mut a, 58, 16);
    assert_eq!(&*a.focused[1], "[four](url)");
}

#[test]
fn review_notes_share_tables_code_and_copy_actions() {
    let mut a = sample();
    a.lists[2][0].body =
        "| File | Note |\n| --- | --- |\n| a.rs | `test` |\n\n~~~bash\n  echo ok\n~~~".into();
    keys(&mut a, "3\n");
    let text = screen(&mut a, 74, 24);
    assert!(
        text.contains("┼") && text.contains("Copy") && !text.contains("~~~"),
        "{text}"
    );
    assert_eq!(a.copies.len(), 2);
    assert_eq!(&*a.copies[1], "  echo ok");
    assert!(a.targets.iter().any(|(_, t)| matches!(t, Target::Copy(1))));
    keys(&mut a, "?");
    screen(&mut a, 74, 24);
    assert!(a.copies.is_empty());
}

#[test]
fn narrow_wrapped_code_remains_reachable_and_copyable() {
    let mut a = markdown_reader(&format!("~~~text\n{}final\n~~~", "字".repeat(200)));
    keys(&mut a, "j");
    screen(&mut a, 32, 9);
    for _ in 0..30 {
        if screen(&mut a, 32, 9).contains("final") {
            break;
        }
        a.key(K::Down);
    }
    assert!(screen(&mut a, 32, 9).contains("final"));
    assert!(a.link().ends_with("#L2"));
    assert_eq!(&*a.focused[0], format!("{}final", "字".repeat(200)));
}

fn click_at(column: u16, row: u16) -> Event {
    Event::Mouse(crossterm::event::MouseEvent {
        column,
        row,
        kind: MouseEventKind::Down(MouseButton::Left),
        modifiers: crossterm::event::KeyModifiers::NONE,
    })
}

#[test]
fn folds_preserve_nested_state_line_numbers_and_search() {
    let mut a = sample();
    a.docs.get_mut("src/lib.rs").unwrap().lines = [
        "fn root() {",
        "    if ready {",
        "        target();",
        "    }",
        "",
        "    match value {",
        "        child();",
        "    }",
        "}",
        "",
        "fn tail() {}",
    ]
    .map(String::from)
    .into();
    let open = screen(&mut a, 80, 21);
    assert!(open.contains("z Fold") && open.contains("child()"));
    let &(r, _) = a
        .targets
        .iter()
        .find(|(_, t)| matches!(t, Target::Fold(1)))
        .unwrap();
    a.event(click_at(r.x, r.y));
    assert!(a.link().ends_with("#L2"));
    let nested = screen(&mut a, 80, 21);
    assert!(!nested.contains("target();") && nested.contains("child();"));
    keys(&mut a, ":6\nz:1\nz");
    let closed = screen(&mut a, 40, 15);
    assert!(!closed.contains("ready") && !closed.contains("child();"));
    assert!(closed.contains("… 7") && closed.contains("z Unfold"));
    keys(&mut a, "j");
    assert!(a.link().ends_with("#L9"));
    keys(&mut a, "kz");
    let reopened = screen(&mut a, 120, 26);
    assert!(
        reopened.contains("ready")
            && !reopened.contains("target();")
            && !reopened.contains("child();")
    );
    keys(&mut a, "z/target\n");
    assert!(a.link().ends_with("#L3"));
    let hit = screen(&mut a, 72, 21);
    assert!(hit.contains("target();") && !hit.contains("child();"));
    keys(&mut a, ":7\n");
    assert!(screen(&mut a, 72, 21).contains("child();"));
    a.key(K::End);
    assert!(a.link().ends_with("#L11"));
}

#[test]
fn fold_end_of_file_and_blank_line_boundaries() {
    let mut empty = Doc::default();
    empty.toggle_fold(0);
    empty.move_source(1);
    assert_eq!(empty.pos, 0);
    let mut d = Doc {
        lines: [
            "one",
            "",
            "  two",
            "   ",
            "  three",
            "",
            "four",
            "    five",
            "        six",
        ]
        .map(String::from)
        .into(),
        ..Default::default()
    };
    d.toggle_fold(0);
    d.move_source(1);
    assert_eq!(d.pos, 5);
    d.toggle_fold(6);
    d.move_source(isize::MAX);
    assert_eq!(d.pos, 6);
    d.reveal(8);
    assert_eq!(d.folds.as_ref().unwrap().count(), 5);
    d.move_source(-isize::MAX);
    assert_eq!(d.pos, 0);
    d.toggle_fold(0);
    assert_eq!(d.folds.as_ref().unwrap().count(), 9);
}

#[test]
fn every_view_can_collapse_restore_and_keep_the_repo_in_the_sidebar() {
    let mut a = sample();
    a.changed.push(File {
        name: "second.rs".into(),
        ..Default::default()
    });
    for tab in 0..5 {
        a.tab = tab;
        a.read = tab == 0 || tab == 4;
        let frame = screen(&mut a, 142, 24);
        let top = frame.lines().next().unwrap();
        assert!(
            top.contains("1 Code") && top.contains("F2 Chat") && !top.contains("OpenCoven/coven")
        );
        assert!(frame
            .lines()
            .nth(1)
            .unwrap()
            .trim_start()
            .starts_with("OpenCoven/coven"));
        let &(toggle, _) = a
            .targets
            .iter()
            .find(|(_, t)| matches!(t, Target::Key(K::Char('b'))))
            .unwrap();
        a.event(click_at(toggle.x, toggle.y));
        let wide = screen(&mut a, 142, 24);
        assert!(wide.contains("b ›") && !a.sidebar_visible() && a.read);
        assert!(!a.targets.iter().any(|(_, t)| matches!(t, Target::Entry(_))));
        if tab != 4 {
            a.switch(tab);
        }
        assert!(!a.sidebar_visible());
        screen(&mut a, 38, 14);
        keys(&mut a, "b");
        assert!(screen(&mut a, 38, 14).contains("b ‹"));
        keys(&mut a, "b");
        assert!(screen(&mut a, 142, 24).contains("b ›"));
        keys(&mut a, "b");
        assert!(screen(&mut a, 142, 24).contains("b ‹"));
        assert!(a.sidebar_visible() && !a.read);
    }
}

#[test]
fn top_row_tabs_never_overlap_chat_at_breakpoints() {
    let mut a = sample();
    for w in 32..=90 {
        a.tab = (w as usize) % 5;
        let frame = screen(&mut a, w, 12);
        let top = frame.lines().next().unwrap();
        assert!(top.ends_with("F2 Chat "), "{w} {top}");
        assert!(
            top.contains("2 PRs") && !top.contains("Pull requests"),
            "{w} {top}"
        );
        if w >= 48 {
            assert!(
                top.contains("4 Commits") && top.contains("5 Diff"),
                "{w} {top}"
            );
        }
        assert!(matches!(a.target(w - 4, 0), Some(Target::Key(K::F(2)))));
        for i in 1..=5 {
            let k = char::from_digit(i, 10).unwrap();
            let x = top.find(k).unwrap() as u16;
            assert!(
                matches!(a.target(x,0),Some(Target::Key(K::Char(key))) if key==k),
                "{w} {top}"
            );
        }
    }
}

#[test]
fn compact_diff_preserves_replacement_side_fragment_and_page_height() {
    let mut a = sample();
    let (before, after) = (39_002, 49_005);
    a.changed[0].patch = format!(
        "@@ -{before} +{after} @@ fn read\n-before\n+{}",
        "after ".repeat(40)
    );
    a.changed[0].del = 1;
    a.changed[0].add = 1;
    a.reparse();
    keys(&mut a, "5");
    let tiny = screen(&mut a, 32, 9);
    assert!(
        tiny.contains(&format!("{before} − before")) && tiny.contains(&format!("{after} + after")),
        "{tiny}"
    );
    assert_eq!(a.height, 5);
    assert_eq!(a.patch.gutter(), 9);
    a.key(K::PageDown);
    let focus = a.pane[4].scroll;
    let part = a.patch.lines[focus];
    assert_eq!(part.side, diff::Side::Plus);
    assert!(part.start > 0);
    for w in [49, 80, 120, 96, 55, 32] {
        screen(&mut a, w, 9);
    }
    assert_eq!(a.pane[4].scroll, focus);
    assert_eq!(a.patch.lines[focus].start, part.start);
}

#[test]
fn zebra_bands_stay_with_wrapped_rows_and_include_the_header() {
    use ratatui::style::Color;
    if crate::theme::mode() == crate::theme::TerminalMode::NoColor {
        return;
    }
    let body="Package | Platform\n--- | ---\n`alpha` | a sufficiently long description to wrap onto several display rows in smaller terminals\nbeta | ok\ngamma | done";
    let mut a = markdown_reader(body);
    for t in [0, 2] {
        a.tab = t;
        a.read = true;
        a.lists[2][0].body = body.into();
        for w in [80, 32, 116] {
            let mut term = Terminal::new(TestBackend::new(w, 32)).unwrap();
            term.draw(|f| a.render(f)).unwrap();
            let b = term.backend().buffer();
            let locate = |needle: &str| {
                b.content
                    .chunks(w as usize)
                    .position(|row| {
                        row.iter()
                            .map(|c| c.symbol())
                            .collect::<String>()
                            .contains(needle)
                    })
                    .unwrap() as u16
            };
            let (title, one, two, three) = (
                locate("Package"),
                locate("alpha"),
                locate("beta"),
                locate("gamma"),
            );
            let ink = |y| b[(w - 4, y)].bg;
            assert_ne!(ink(title), Color::Reset);
            assert_ne!(ink(title), ink(one));
            assert_ne!(ink(title), ink(two));
            assert_ne!(ink(one), ink(two));
            assert_eq!(ink(one), ink(three));
            assert!((one..two).all(|i| ink(i) == ink(one)));
        }
    }
}

#[test]
fn collapsing_sidebar_preserves_paragraph_below_wrapped_code() {
    let mut a = sample();
    a.lists[2][0].body = format!(
        "~~~\n{}\n~~~\nTarget paragraph\n{}",
        "abcdefgh ".repeat(120),
        "more\n".repeat(30)
    );
    keys(&mut a, "3\n");
    for _ in 0..40 {
        let screen = screen(&mut a, 96, 13);
        if screen.lines().nth(2).unwrap().contains("Target paragraph") {
            break;
        }
        a.key(K::Down);
    }
    for width in [96, 96, 40, 120] {
        let frame = screen(&mut a, width, 13);
        assert!(
            frame.lines().nth(2).unwrap().contains("Target paragraph"),
            "{frame}"
        );
        if width == 96 && a.sidebar_visible() {
            keys(&mut a, "b");
        }
    }
}

#[test]
fn pr_list_identifies_author_truncation_and_filter_matches() {
    let mut a = sample();
    a.lists[1][0].title = "A deliberately long title ".repeat(6);
    a.lists[1][0].meta = "@reviewer · 2026-12-17\nfeature → main".into();
    a.lists[1][0].state = "DRAFT".into();
    keys(&mut a, "2");
    let view = screen(&mut a, 96, 18);
    assert!(view.lines().nth(2).unwrap().starts_with("› #22  DRAFT"));
    assert!(view
        .lines()
        .nth(2)
        .unwrap()
        .split("A deliberately")
        .next()
        .unwrap()
        .contains("@reviewer"));
    assert!(view.lines().nth(4).unwrap().contains('…'));
    assert!(view.contains("PR #22"));
    keys(&mut a, "?");
    assert!(screen(&mut a, 96, 28).matches("PRs").count() >= 2);
    a.key(K::Esc);
    keys(&mut a, "/@reviewer");
    let prompt = screen(&mut a, 60, 16);
    assert!(prompt.contains("1/1") && prompt.contains("#22  A deliberately"));
    keys(&mut a, "x");
    let narrow = screen(&mut a, 32, 9);
    assert!(
        narrow.contains("0/0") && narrow.contains("No matches") && narrow.contains("Esc Cancel")
    );
}

#[test]
fn cancelling_or_clearing_filters_keeps_the_record_and_scroll() {
    let mut a = sample();
    a.lists[2].push(Item {
        id: "87".into(),
        title: "Second".into(),
        body: "A paragraph\n".repeat(60),
        ..Default::default()
    });
    keys(&mut a, "3/#87\n");
    screen(&mut a, 120, 16);
    a.key(K::PageDown);
    let before = screen(&mut a, 120, 16);
    let offset = a.pane[2].scroll;
    assert!(offset > 0 && before.contains("/ #87 ×"));
    keys(&mut a, "/nothing");
    assert!(screen(&mut a, 120, 16).contains("No matches"));
    a.key(K::Esc);
    assert_eq!(before, screen(&mut a, 120, 16));
    let button = a
        .targets
        .iter()
        .find(|(_, t)| matches!(t, Target::ClearFilter))
        .unwrap()
        .0;
    a.event(click_at(button.right() - 2, button.y));
    assert!(a.read && a.pane[2].filter.is_empty());
    assert_eq!(a.selected(2), Some(1));
    assert_eq!(a.pane[2].scroll, offset);
    assert!(screen(&mut a, 120, 16).contains("2/2"));
    keys(&mut a, "/Second\n");
    a.key(K::Esc);
    assert!(screen(&mut a, 32, 9).contains("Esc Clear"));
    a.key(K::Esc);
    assert!(a.pane[2].filter.is_empty());
    assert_eq!(a.selected(2), Some(1));
}

#[test]
fn cancelling_diff_filter_preserves_the_hunk_and_file() {
    let mut a = sample();
    a.changed.insert(
        0,
        File {
            name: "other.rs".into(),
            ..Default::default()
        },
    );
    keys(&mut a, "5/lib\n");
    screen(&mut a, 142, 24);
    keys(&mut a, "n");
    let before = screen(&mut a, 142, 24);
    assert!(before.contains("Hunk 2/2"));
    keys(&mut a, "/");
    for _ in 0..3 {
        a.key(K::Backspace);
    }
    keys(&mut a, "other");
    assert!(screen(&mut a, 142, 24).contains("other.rs"));
    a.key(K::Esc);
    assert_eq!(screen(&mut a, 142, 24), before);
    a.key(K::Esc);
    a.key(K::Esc);
    assert_eq!(a.selected(4), Some(1));
    assert!(screen(&mut a, 142, 24).contains("Hunk 2/2"));
}

#[test]
fn tree_and_finder_keep_filename_endings_visible() {
    let mut a = sample();
    let path = "src/very/deep/directory/containing/long_module_spec.rs";
    a.tree.push(Entry {
        name: path.into(),
        dir: false,
        depth: 5,
    });
    a.paths.push((path.into(), String::new()));
    let tree = screen(&mut a, 92, 18);
    assert!(tree.contains("long_…ec.rs"), "{tree}");
    keys(&mut a, "tlong");
    let finder = screen(&mut a, 32, 9);
    assert!(finder.contains("long_module_spec.rs"), "{finder}");
}

#[test]
fn picker_shrinks_without_moving_input_or_leaving_old_click_targets() {
    let mut a = sample();
    for n in 100..130 {
        a.lists[1].push(Item {
            id: n.to_string(),
            title: format!("Change {n}"),
            ..Default::default()
        });
    }
    keys(&mut a, "2/");
    let all = screen(&mut a, 100, 32);
    let prompt = |text: &str| text.lines().position(|s| s.contains("Filter  ")).unwrap();
    let bottom = |text: &str| text.lines().position(|s| s.contains("Enter Open")).unwrap();
    assert!(all.contains("1/31"));
    keys(&mut a, "#121");
    let single = screen(&mut a, 100, 32);
    assert_eq!(prompt(&all), prompt(&single));
    assert!(bottom(&single) < bottom(&all));
    assert_eq!(a.targets.len(), 1);
    assert!(a.target(20, bottom(&all) as u16 - 1).is_none());
    let (button, _) = a.targets[0];
    a.event(click_at(button.x, button.y));
    assert_eq!(a.detail().unwrap().id, "121");
}

#[test]
fn markdown_media_uses_the_selected_revision_and_esc_restores_position() {
    let mut a = sample();
    // Deliberately invalid object ID so no test can start a network request.
    a.paths.insert(1, ("demo.png".into(), "invalid".into()));
    a.open("README.md".into());
    a.read = true;
    let doc = a.docs.get_mut("README.md").unwrap();
    doc.lines = vec![
        "# Hi".into(),
        "![Demo](demo.png)".into(),
        "```".into(),
        "![code](demo.png)".into(),
        "```".into(),
    ];
    doc.markdown = true;
    doc.pos = 1;
    let view = screen(&mut a, 90, 20);
    assert_eq!(view.matches("↵ Image").count(), 1);
    assert!(a.targets.iter().any(|(_, t)| matches!(t, Target::Media(1))));
    a.event(key(K::Enter));
    assert_eq!(a.file, "demo.png");
    assert!(a.player.is_some() && a.busy());
    assert!(a.player.as_ref().unwrap().graphics.view.full);
    a.event(key(K::Esc));
    assert_eq!(a.file, "README.md");
    assert_eq!(a.docs[&a.file].pos, 1);
    assert_eq!(a.last, "src/lib.rs");
    assert!(a.player.is_none() && !a.busy());
    a.docs.get_mut("README.md").unwrap().pos = 3;
    a.event(key(K::Enter));
    assert_eq!(a.file, "README.md");
}

#[test]
fn clicking_media_caption_fills_viewport_and_restores_original_markdown_cursor() {
    let mut a = sample();
    a.paths.insert(1, ("demo.gif".into(), "invalid".into()));
    a.open("README.md".into());
    a.read = true;
    let doc = a.docs.get_mut("README.md").unwrap();
    doc.markdown = true;
    doc.lines = vec![
        "A long sentence ".repeat(12),
        "![Playback](demo.gif)".into(),
    ];
    doc.part = 1;
    let before = screen(&mut a, 96, 22);
    let hits: Vec<_> = a
        .targets
        .iter()
        .filter_map(|(r, t)| matches!(t, Target::Media(1)).then_some(*r))
        .collect();
    assert_eq!(hits.len(), 2);
    for hit in hits {
        a.event(click_at(hit.x, hit.y));
        for (w, h) in [(96, 22), (24, 8), (191, 62)] {
            let focus = screen(&mut a, w, h);
            assert!(
                focus.contains("Esc") && focus.contains("demo.gif"),
                "{focus}"
            );
            assert!(!focus.contains("1 Code"));
            assert!(a
                .targets
                .iter()
                .any(|(area, target)| *area == Rect::new(0, 0, w, h - 1)
                    && matches!(target, Target::Body)));
        }
        a.event(click_at(2, 61));
        assert_eq!(a.file, "README.md");
        assert_eq!(a.docs[&a.file].part, 1);
        assert_eq!(screen(&mut a, 96, 22), before);
    }
}

#[test]
fn tree_click_and_inline_preview_both_focus_media_and_exit_to_the_tree() {
    for file in ["demo.png", "demo.svg", "demo.gif", "demo.webm", "demo.mp4"] {
        let mut a = sample();
        a.paths.insert(1, (file.into(), "invalid".into()));
        a.rebuild();
        a.read = false;
        screen(&mut a, 120, 25);
        let (hit, _) = *a
            .targets
            .iter()
            .find(|(_, t)| matches!(t,Target::Entry(i) if a.tree[*i].name==file))
            .unwrap();
        a.event(click_at(hit.x, hit.y));
        assert!(a.read && a.player.as_ref().unwrap().graphics.view.full);
        assert!(screen(&mut a, 120, 25).contains("Esc  Close"));
        a.event(key(K::Char('f')));
        assert!(screen(&mut a, 120, 25).contains("1 Code"));
        a.event(click_at(85, 12));
        assert!(a.player.as_ref().unwrap().graphics.view.full);
        a.event(key(K::Esc));
        assert!(!a.read && !a.player.as_ref().unwrap().graphics.view.full);
        assert_eq!(a.tree[a.pane[0].pos].name, file);
    }
}

#[test]
fn media_only_tree_waits_for_a_file_selection() {
    let mut a = sample();
    let paths = vec![("video.mp4".into(), "c".repeat(40))];
    a.tx.send((0, a.seq[0], Ok(Data::Index("a".repeat(40), paths, vec![]))))
        .unwrap();
    assert!(a.poll());
    assert!(a.player.is_none() && !a.read);
    assert!(screen(&mut a, 60, 15).contains("video.mp4"));
}

#[test]
fn refresh_failure_keeps_last_good_file_and_discussion() {
    let mut a = sample();
    a.read = true;
    for (t, content) in [
        (0, "fn foo()"),
        (1, "Closes #12"),
        (2, "Report"),
        (3, "Fix"),
        (4, "src/lib.rs"),
    ] {
        a.tab = t;
        a.busy[t] = true;
        assert!(screen(&mut a, 126, 32).contains(content), "loading {t}");
        a.tx.send((t, a.seq[t], Err("Refresh unavailable".into())))
            .unwrap();
        assert!(a.poll());
        let view = screen(&mut a, 126, 32);
        assert!(
            view.contains(content) && view.contains("Refresh unavailable"),
            "{view}"
        );
    }
    for (t, route) in [(1, "pulls"), (2, "issues"), (3, "commits")] {
        a.tab = t;
        a.lists[t].clear();
        assert_eq!(
            a.link(),
            format!("https://github.com/OpenCoven/coven/{route}")
        );
    }
}

#[test]
fn codiff_pairs_consecutive_runs_and_searches_exact_source_positions() {
    use diff::Side;
    let mut a = sample();
    let long = format!("{} 界 e\u{301} 👩‍💻 needle", "abcd ".repeat(29));
    a.changed[0].patch=format!("--- a/lib.rs\n+++ b/lib.rs\n@@ -1,2 +1,2 @@\n-let old = 1;\n+let new = 1;\n--- keep\n+{long}");
    a.changed[0].add = 2;
    a.reparse();
    assert_eq!(a.rows.len(), 3);
    assert_eq!(a.rows[2].left.as_ref().unwrap().1, "-- keep");
    keys(&mut a, "5");
    for (w, h) in [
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
        (33, 42),
    ] {
        screen(&mut a, w, h);
        keys(&mut a, "fneedle\n");
        let picture = screen(&mut a, w, h);
        let line = a.patch.lines[a.pane[4].scroll];
        assert_eq!(line.index, 2, "{picture}");
        if a.patch.split {
            assert!(picture.contains("needle"), "{picture}");
        } else {
            let order: Vec<_> = a
                .patch
                .lines
                .iter()
                .filter(|l| l.start == 0 && l.index != 0)
                .map(|l| (l.index, l.side))
                .collect();
            assert_eq!(
                order,
                [
                    (1, Side::Minus),
                    (1, Side::Plus),
                    (2, Side::Minus),
                    (2, Side::Plus)
                ]
            );
            assert_eq!(line.side, Side::Plus);
            assert!((line.start..line.end).contains(&long.find("needle").unwrap()));
        }
    }
}

#[test]
fn codiff_changed_words_and_independent_comment_states_reach_the_terminal() {
    use ratatui::style::Modifier;
    let mut a = sample();
    a.changed[0].patch = [
        "@@ -1,3 +1,3 @@",
        "-let total = price * 2;",
        "+let total = price * quantity;",
        "-/* a",
        "+// a",
        " let count = 1;",
        "@@ -9 +9 @@",
        " let end = 2;",
    ]
    .join("\n");
    a.changed[0].add = 2;
    a.reparse();
    keys(&mut a, "5");
    for width in [148, 80] {
        let mut term = Terminal::new(TestBackend::new(width, 24)).unwrap();
        term.draw(|f| a.render(f)).unwrap();
        let buf = term.backend().buffer();
        let accented: String = buf
            .content
            .iter()
            .filter(|cell| cell.modifier.contains(Modifier::UNDERLINED))
            .map(|cell| cell.symbol())
            .collect();
        assert!(accented.contains("2quantity"), "{accented}");
        let italic: String = buf
            .content
            .iter()
            .filter(|cell| cell.modifier.contains(Modifier::ITALIC))
            .map(|cell| cell.symbol())
            .collect();
        assert_eq!(
            italic.matches("let count").count(),
            usize::from(a.patch.split)
        );
        assert!(!italic.contains("let end"));
    }
}

#[test]
fn viewed_clicks_follow_original_file_through_filter_and_clear_on_refresh() {
    let mut a = sample();
    a.changed.push(File {
        name: "other.rs".into(),
        patch: "@@ -0,0 +1 @@\n+ok".into(),
        add: 1,
        ..Default::default()
    });
    keys(&mut a, "5");
    screen(&mut a, 150, 32);
    let (hit, _) = a
        .targets
        .iter()
        .find(|(_, target)| matches!(target, Target::Viewed(1)))
        .unwrap();
    a.event(click_at(hit.x, hit.y));
    assert_eq!(a.selected(4), Some(0));
    assert!(screen(&mut a, 150, 32).contains("1/2 viewed"));
    keys(&mut a, "/other\n");
    assert_eq!(a.selected(4), Some(1));
    assert!(screen(&mut a, 80, 24).contains("[x]"));
    keys(&mut a, "x");
    assert!(a.viewed.is_empty());
    keys(&mut a, "x");
    let (kind, item) = a.source.clone().unwrap();
    a.tx.send((
        4,
        a.seq[4],
        Ok(Data::Diff(kind, item, std::mem::take(&mut a.changed))),
    ))
    .unwrap();
    a.poll();
    assert!(a.viewed.is_empty());
}
