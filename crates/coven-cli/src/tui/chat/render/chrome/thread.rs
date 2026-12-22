use super::*;

// Logical row ranges are independent of scrolling. Only visible cells get
// a background, so an offscreen card costs no additional buffer work.
enum Backdrop {
    Prompt,
    Reply,
}
// Read-only replay is immutable and can be reused across scroll events.
#[derive(Default)]
pub(in crate::tui::chat) struct Transcript {
    shape: (u16, u16, bool),
    rows: Vec<Line<'static>>,
    copy_rows: Vec<(std::ops::Range<usize>, usize, bool)>,
    backgrounds: Vec<(std::ops::Range<usize>, Backdrop)>,
}

impl Transcript {
    fn append(&mut self, role: &MessageRole, who: &str, text: &str, raised: bool) {
        let (width, height, diagnostics) = self.shape;
        let w = width as usize;
        let indent = if w >= 68 { 7 } else { 3 };
        let roomy = height >= 33;
        let rows = &mut self.rows;
        let backgrounds = &mut self.backgrounds;
        if height >= 23 && !rows.is_empty() {
            rows.push(Line::default());
        }
        let start = rows.len();
        match role {
            MessageRole::User => {
                let left = if w >= 60 { 7 } else { 6 };
                let air = roomy;
                if air {
                    rows.push(Line::default());
                }
                let mut first = true;
                for line in text.split('\n') {
                    let first_row = rows.len();
                    for part in textwrap::wrap(line, w - left - 2) {
                        let tag = if first { "You" } else { "   " };
                        rows.push(Line::from(vec![
                            Span::styled(
                                format!("{tag:>width$}  ", width = left - 2),
                                dim().bold(),
                            ),
                            Span::styled(part.into_owned(), ink()),
                        ]));
                        first = false;
                    }
                    self.copy_rows.push((first_row..rows.len(), left, false));
                }
                if air {
                    rows.push(Line::default());
                }
                backgrounds.push((start..rows.len(), Backdrop::Prompt));
            }
            MessageRole::Agent => {
                let pad = if raised {
                    1 + usize::from(height >= 27)
                } else {
                    0
                };
                rows.resize(rows.len() + pad, Line::default());
                let mut spans = vec![];
                if indent == 7 {
                    let initial = who
                        .chars()
                        .find(char::is_ascii_alphanumeric)
                        .unwrap_or('•')
                        .to_ascii_uppercase();
                    spans.push(Span::raw("  "));
                    spans.push(Span::styled(
                        format!(" {initial} "),
                        ink().bold().bg(Surface::Selection.color()),
                    ));
                } else {
                    spans.push(Span::raw(" "));
                }
                spans.push(Span::styled("• ", theme::ratatui_style(PRIMARY).bold()));
                spans.push(Span::styled(
                    truncate_for_width(who, w - indent - 2),
                    ink().bold(),
                ));
                rows.push(Line::from(spans));
                if height >= 25 {
                    rows.push(Line::default());
                }
                let content = if !diagnostics && who.eq_ignore_ascii_case("codex") {
                    compact_codex_startup(text)
                } else {
                    std::borrow::Cow::Borrowed(text)
                };
                let first = rows.len();
                agent_rows(rows, &content, w - indent - 1, |range, skip, code| {
                    self.copy_rows.push((range, skip + indent - 2, code));
                });
                for row in &mut rows[first..] {
                    row.spans
                        .insert(0, Span::raw(if indent == 7 { "     " } else { " " }));
                }
                if raised {
                    rows.resize(rows.len() + pad, Line::default());
                    backgrounds.push((start..rows.len(), Backdrop::Reply));
                }
            }
            MessageRole::System | MessageRole::Tool => {
                let mut mark = if matches!(role, MessageRole::System) {
                    "✱ "
                } else {
                    "  "
                };
                for line in text.lines() {
                    let first_row = rows.len();
                    for part in textwrap::wrap(line, w - 4) {
                        rows.push(Line::from(vec![
                            Span::styled(mark, theme::ratatui_style(PRIMARY)),
                            Span::styled(part.into_owned(), dim()),
                        ]));
                        mark = "  ";
                    }
                    self.copy_rows.push((first_row..rows.len(), 2, false));
                }
            }
        }
    }
}

fn paint(
    f: &mut Frame,
    r: Rect,
    layout: &Transcript,
    scroll: usize,
    previous: usize,
    focus: bool,
    map: &mut crate::tui::chat::selection::TextMap,
) -> (usize, usize) {
    let rows = &layout.rows;
    let roomy = layout.shape.1 >= 33;
    let bottom = rows.len().saturating_sub(r.height as usize);
    let offset = if scroll >= previous {
        bottom
    } else {
        scroll.min(bottom)
    };
    let top = r.bottom() - r.height.min(rows.len().min(u16::MAX as usize) as u16);
    let first = layout
        .backgrounds
        .partition_point(|(range, _)| range.end <= offset);
    for (range, bg) in &layout.backgrounds[first..] {
        if range.start >= offset + r.height as usize {
            break;
        }
        let n = range.len();
        for pos in range.start.max(offset)..range.end.min(offset + r.height as usize) {
            let y = top + (pos - offset) as u16;
            let j = pos - range.start;
            match bg {
                Backdrop::Prompt => {
                    if !focus {
                        prompt(f.buffer_mut(), stripe(r, y), j, n, roomy)
                    }
                }
                Backdrop::Reply => card(f.buffer_mut(), stripe(r, y), j, n),
            }
        }
    }
    for (i, line) in rows.iter().skip(offset).take(r.height as usize).enumerate() {
        // Reserve the left border on framed rows. Leading spaces in
        // Markdown and the sender badge otherwise erase the outline.
        let y = top + i as u16;
        let framed = f.buffer_mut()[(r.x, y)].symbol() == "│";
        f.render_widget(line, Rect::new(r.x, y, r.width - 1, 1));
        if framed {
            f.buffer_mut()[(r.x, y)].set_char('│').set_fg(tint(
                Surface::Selection,
                Surface::Accent,
                0.14,
            ));
        }
    }

    let first = layout
        .copy_rows
        .partition_point(|(range, _, _)| range.end <= offset);
    for (range, skip, code) in &layout.copy_rows[first..] {
        if range.start >= offset + r.height as usize {
            break;
        }
        let visible = range.start.max(offset)..range.end.min(offset + r.height as usize);
        let start = top + (visible.start - offset) as u16;
        let mut parts = Vec::new();
        for line in &rows[visible] {
            let s = line.to_string();
            let payload = s.char_indices().nth(*skip).map_or("", |(i, _)| &s[i..]);
            parts.push(payload.trim_end().to_owned());
        }
        let area = Rect::new(
            r.x + *skip as u16,
            start,
            r.width.saturating_sub(*skip as u16 + 1),
            1,
        );
        map.wrapped(r.x, area, &parts, *code);
    }
    (offset, bottom)
}
pub(super) fn history(f: &mut Frame, app: &mut App, col: Rect, top: u16) {
    let r = Rect::new(col.x, top, col.width, col.bottom().saturating_sub(top + 2));
    let view = app.rail.history.as_mut().unwrap();
    let shape = (r.width, f.area().height.min(33), false);
    let mut status = "Read only · Recorded chat";
    if let Some(messages) = &view.messages {
        if view.layout.shape != shape {
            let mut layout = Transcript {
                shape,
                ..Default::default()
            };
            for (i, (question, answer)) in messages.turns.iter().enumerate() {
                layout.append(&MessageRole::User, "You", question, false);
                if !answer.is_empty() {
                    layout.append(
                        &MessageRole::Agent,
                        &super::super::super::browser::safe_text(&view.session.harness, 64)
                            .replace('\n', " "),
                        answer,
                        i + 1 == messages.turns.len(),
                    );
                } else {
                    layout.append(
                        &MessageRole::System,
                        "",
                        "No captured reply · F5 Evidence",
                        false,
                    );
                }
            }
            view.layout = layout;
        }
        if messages.partial {
            status = "Read only · Partial history";
        }
        (view.offset, view.bottom) = paint(
            f,
            r,
            &view.layout,
            view.offset,
            view.bottom,
            false,
            &mut app.copy_map,
        );
    } else if view.loading() {
        status = "Loading chat…"
    } else {
        status = "Chat unavailable";
    }
    app.chat_page = usize::from(r.height.saturating_sub(1).max(1));
    let from_chats = view.from_chats;
    let y = col.bottom() - 2;
    f.render_widget(Line::styled(status, dim()), stripe(col, y));
    button(
        f,
        app,
        (col.x, y + 1),
        "Esc",
        if from_chats { "Chats" } else { "Chat" },
        ChatAction::Key(K::Esc),
    );
    button(
        f,
        app,
        (col.x + 11, y + 1),
        "F5",
        "Evidence",
        ChatAction::Key(K::F(5)),
    );
    if col.width >= 39 {
        button(
            f,
            app,
            (col.x + 25, y + 1),
            "F3",
            "Sessions",
            ChatAction::Key(K::F(3)),
        );
    }
}

fn prompt(buf: &mut Buffer, r: Rect, j: usize, n: usize, roomy: bool) {
    if theme::mode() == TerminalMode::NoColor {
        return;
    }
    for i in 0..r.width {
        let bg = tint(
            Surface::Field,
            Surface::Ground,
            1.2 * i as f32 / r.width as f32,
        );
        let cell = &mut buf[(r.x + i, r.y)];
        if roomy && (j == 0 || j + 1 == n) {
            cell.set_char(if j == 0 { '▄' } else { '▀' }).set_fg(bg);
        } else {
            cell.set_bg(bg);
        }
    }
}

fn card(buf: &mut Buffer, r: Rect, j: usize, h: usize) {
    let y = r.y;
    let border = Style::default().fg(tint(Surface::Selection, Surface::Accent, 0.14));
    if j == 0 || j + 1 == h {
        let (a, b) = if j == 0 {
            ('╭', '╮')
        } else {
            ('╰', '╯')
        };
        buf.set_string(
            r.x,
            y,
            format!("{a}{}{b}", "─".repeat((r.width - 2) as usize)),
            border,
        );
        return;
    }
    buf.set_style(r, Style::default().bg(Surface::Card.color()));
    buf[(r.x, y)].set_char('│').set_style(border);
    buf[(r.right() - 1, y)].set_char('│').set_style(border);
    if j > 3 || r.width < 58 || theme::mode() == TerminalMode::NoColor {
        return;
    }
    let n = r.width * 45 / 100;
    for i in 0..n {
        let mut bits = 0;
        let mut count = 0;
        for col in 0..2 {
            let t = (2 * i + col) as f32 / (2 * n) as f32;
            let s = 1. - t;
            // Silver detail from the study. Text paints last.
            for k in 0..40 {
                let k = k as f32;
                let v = s * s * s * (15. + 2. * k)
                    + 3. * s * s * t * (-106. + 4. * k)
                    + 3. * s * t * t * (205. - 6. * k)
                    + t * t * t * (-32. + 3.5 * k);
                let p = ((v - 8.) * 20. / 108.).floor() as i32 - 4 * (j as i32 - 1);
                if (0..4).contains(&p) {
                    bits |= DOTS[4 * col as usize + p as usize];
                    count += 1;
                }
            }
        }
        let t = i as f32 / n as f32;
        let cell = &mut buf[(r.right() - 1 - n + i, y)];
        let shade = (t * t * (0.24 + count as f32 / 110.)).min(0.48);
        cell.set_bg(tint(Surface::Card, Surface::Selection, t * t / (j as f32)));
        if bits != 0 {
            cell.set_char(braille(bits))
                .set_fg(tint(Surface::Card, Surface::Accent, shade));
        }
    }
}
