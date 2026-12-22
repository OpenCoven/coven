use super::*;

pub(super) fn split(app: &mut App, area: Rect) -> (Option<Rect>, Rect) {
    let docked = area.width >= 102 && area.height >= 16;
    if app.focus_chat || (!app.rail.focused && (app.rail.collapsed || !docked)) {
        return (None, area);
    }
    let width = if docked {
        (area.width / 5).clamp(25, 36)
    } else {
        area.width.min(36)
    };
    let r = Rect::new(area.x, area.y, width, area.height);
    app.rail.area = r;
    let chat = if docked {
        Rect::new(r.right(), area.y, area.width - width, area.height)
    } else {
        area
    };
    (Some(r), chat)
}

fn plain(s: &str) -> String {
    s.chars()
        .take(128)
        .filter(|c| !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        .collect()
}
pub(super) fn draw(f: &mut Frame, app: &mut App, r: Rect) {
    app.copy_map.exclude(r);
    f.render_widget(Clear, r);
    let card = Surface::Card.color();
    let focused = app.rail.focused;
    let accent = theme::ratatui_style(PRIMARY_STRONG);
    let w = (r.width - 4) as usize;
    f.render_widget(
        Block::default()
            .borders(Borders::RIGHT)
            .border_style(if focused { accent } else { edge() })
            .style(Style::default().bg(card)),
        r,
    );
    let project = std::path::Path::new(app.project_label())
        .file_name()
        .and_then(|p| p.to_str())
        .unwrap_or(app.project_label());
    let y = r.y + if r.height >= 29 { 2 } else { 1 };
    let title = truncate_for_width(&plain(project), w - 3);
    f.buffer_mut().set_string(r.x + 2, y, title, ink().bold());
    let hide = Rect::new(r.right() - 5, y, 3, 1);
    f.render_widget(
        Line::styled(" ‹ ", dim().bold().bg(Surface::Selection.color())),
        hide,
    );
    app.chat_hits.push((hide, ChatAction::HideRail));
    let y = y + if r.height >= 19 { 3 } else { 2 };
    button(
        f,
        app,
        (r.x + 1, y),
        "F6",
        "Chats",
        ChatAction::Key(K::F(6)),
    );
    let n = app.rail.rows.len();
    let top = y + if r.height >= 19 { 2 } else { 1 };
    let step = if r.height >= 19 { 2 } else { 1 };
    let page = usize::from((r.bottom() - top - 2) / step).max(1);
    app.rail.page = page;
    let index = app.rail.selected.min(n.saturating_sub(1));
    let start = index.saturating_sub(page / 2).min(n.saturating_sub(page));
    let active = app.workspace.timeline.session();
    for (i, (session, count)) in app.rail.rows.iter().enumerate().skip(start).take(page) {
        let row = Rect::new(r.x, top + (i - start) as u16 * step, r.width - 1, step);
        let current = active == Some(&session.id);
        let selected = if focused {
            i == index
        } else {
            app.rail
                .history
                .as_ref()
                .is_some_and(|view| view.session.id == session.id)
        };
        if selected || current {
            f.buffer_mut().set_style(
                row,
                Style::default().bg(if selected {
                    Surface::Selection.color()
                } else {
                    Surface::Field.color()
                }),
            );
        }
        let mark = if selected {
            "›"
        } else if current {
            "•"
        } else {
            " "
        };
        let name = plain(&session.title);
        let title = if name.trim().is_empty() {
            "Untitled chat"
        } else {
            name.trim()
        };
        f.buffer_mut().set_string(row.x + 1, row.y, mark, accent);
        let visible = truncate_for_width(title, w - 1);
        app.copy_map.value(
            r.x,
            Rect::new(row.x + 3, row.y, w as u16, 1),
            &visible,
            title,
        );
        f.buffer_mut().set_string(
            row.x + 3,
            row.y,
            visible,
            if current || selected {
                ink().bold()
            } else {
                ink()
            },
        );
        if step > 1 {
            let mut tag = plain(&session.harness);
            if *count > 1 {
                tag.push_str(&format!(" · {count} turns"))
            }
            if current {
                tag.push_str(if app.is_responding {
                    " · Streaming"
                } else {
                    " · Current"
                })
            } else if let Some(day) = session.updated_at.get(..10) {
                tag.push_str(&format!(" · {}", plain(day)))
            }
            f.buffer_mut()
                .set_string(row.x + 3, row.y + 1, truncate_for_width(&tag, w - 1), dim());
        }
        app.chat_hits.push((row, ChatAction::Chat(i)));
    }
    if n == 0 {
        let text = if app.rail.loading() {
            "Loading chats…"
        } else if app.rail.unavailable {
            "Daemon unavailable"
        } else {
            "No chats here yet"
        };
        f.buffer_mut().set_string(r.x + 2, top, text, dim());
    }
    let hint = if focused {
        if n == 0 {
            "R Retry   Esc Back"
        } else {
            "↵ Open   Esc Back"
        }
    } else if n == 0 {
        ""
    } else if n > page {
        "Scroll for more"
    } else {
        "Click to open"
    };
    f.buffer_mut()
        .set_string(r.x + 2, r.bottom() - 2, hint, dim());
}
