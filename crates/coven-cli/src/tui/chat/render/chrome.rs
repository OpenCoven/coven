//! Read-only history, keyboard guide and command discovery shared with Home.
mod rail;
mod thread;
use super::home::motion::{braille, DOTS};
use super::*;
use crossterm::event::KeyCode as K;
use ratatui::{buffer::Buffer, style::Color};
use theme::{Appearance, Rgb, TerminalMode};
pub(in crate::tui::chat) use thread::Transcript;

fn stripe(r: Rect, y: u16) -> Rect {
    Rect::new(r.x, y, r.width, 1)
}
fn dim() -> Style {
    theme::ratatui_style(TEXT_DIM)
}
fn ink() -> Style {
    theme::ratatui_style(TEXT)
}
fn edge() -> Style {
    Style::default().fg(tint(Surface::Ground, Surface::Selection, 1.))
}
fn tint(a: Surface, b: Surface, t: f32) -> Color {
    let appearance = theme::appearance();
    resolve(a.rgb(appearance).lerp(b.rgb(appearance), t))
}
fn resolve(rgb: Rgb) -> Color {
    theme::ratatui_color_for(rgb, theme::mode(), Appearance::Dark)
}
pub(super) fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let (rail, col) = rail::split(app, area);
    app.chat_hits.clear();
    recorded_chat(f, app, col);
    if let Some(r) = rail {
        if r.intersects(col) {
            app.chat_hits.clear();
            app.copy_map.exclude(r);
        }
        rail::draw(f, app, r);
    }
}

fn button(
    f: &mut Frame,
    app: &mut App,
    pos: (u16, u16),
    key: &str,
    label: &str,
    action: ChatAction,
) -> u16 {
    let (x, y) = pos;
    let cap = Span::styled(
        format!(" {key} "),
        ink().bold().bg(Surface::Selection.color()),
    );
    let mut spans = vec![cap];
    if !label.is_empty() {
        spans.push(Span::styled(format!(" {label}"), dim()));
    }
    let line = Line::from(spans);
    let w = line.width() as u16;
    let r = Rect::new(x, y, w, 1);
    f.render_widget(line, r);
    app.chat_hits.push((r, action));
    x + w
}

pub(super) fn recorded_chat(f: &mut Frame, app: &mut App, col: Rect) {
    let top = header(f, app, col);
    thread::history(f, app, col, top);
}

fn header(f: &mut Frame, app: &mut App, r: Rect) -> u16 {
    let y = r.y + u16::from(r.height >= 19);
    if let Some(view) = &app.rail.history {
        let title = super::super::browser::safe_text(&view.session.title, 128).replace('\n', " ");
        f.render_widget(
            Line::styled(format!("  {title}"), ink().bold()),
            stripe(r, y),
        );
    }
    y + 1
}

pub(super) fn palette(f: &mut Frame, app: &mut App, body: Rect) {
    let suggestions = app.slash_suggestions();
    let (title, count, index) = ("COMMANDS", suggestions.len(), app.slash_suggestion_index);
    if count == 0 || body.height < 4 {
        return;
    }
    let selected = index.min(count - 1);
    let step = if body.height >= 24 { 2 } else { 1 };
    let detail = body.height >= 10;
    let chrome = 3 + if detail { 2 } else { 0 };
    let room = usize::from((body.height - chrome) / step).min(7).min(count);
    let h = chrome + room as u16 * step;
    let r = Rect::new(body.x, body.bottom() - h, body.width, h);
    panel(f, r);
    let position = format!("{} / {count}", selected + 1);
    f.buffer_mut()
        .set_string(r.x + 3, r.y + 1, title, dim().bold());
    f.buffer_mut().set_string(
        r.right() - 3 - position.width() as u16,
        r.y + 1,
        position,
        dim(),
    );
    let start = (selected + 1).saturating_sub(room);
    let entries = suggestions
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name, c.summary, ChatAction::Complete(i)));
    for (i, (name, info, action)) in entries.enumerate().skip(start).take(room) {
        let y = r.y + 2 + (i - start) as u16 * step;
        let row = Rect::new(r.x + 1, y, r.width - 2, 1);
        let active = i == selected;
        let style = if active {
            ink().bg(Surface::Selection.color()).bold()
        } else {
            dim()
        };
        f.buffer_mut().set_style(row, style);
        let col = if r.width >= 64 {
            21
        } else {
            (r.width / 2).min(18)
        };
        if active {
            f.buffer_mut().set_string(r.x + 2, y, "›", style);
        }
        f.buffer_mut().set_string(
            r.x + 4,
            y,
            truncate_for_width(name, (col - 5) as usize),
            ink(),
        );
        f.buffer_mut().set_string(
            r.x + col,
            y,
            truncate_for_width(info, (r.width - col - 2) as usize),
            style,
        );
        app.chat_hits.push((
            Rect {
                height: step,
                ..row
            },
            action,
        ));
        if active && detail {
            f.render_widget(
                Line::styled("─".repeat((r.width - 4) as usize), edge()),
                Rect::new(r.x + 2, r.bottom() - 3, r.width - 4, 1),
            );
            let hint = if info.width() > usize::from(r.width - col - 2) {
                info.to_string()
            } else {
                format!("{}  ·  Tab completes the command", name)
            };
            f.buffer_mut().set_string(
                r.x + 3,
                r.bottom() - 2,
                truncate_for_width(&hint, (r.width - 6) as usize),
                dim(),
            );
        }
    }
}

fn panel(f: &mut Frame, r: Rect) {
    f.render_widget(Clear, r);
    f.render_widget(
        Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(Style::default().fg(tint(Surface::Selection, Surface::Accent, 0.2)))
            .style(Style::default().bg(Surface::Card.color())),
        r,
    );
}

const GUIDE: &[(char, &str, &str)] = &[
    ('C', "Commands", "/"),
    ('H', "Harness", "Alt H"),
    ('G', "GitHub", "F2"),
    ('R', "Sessions", "F3"),
    ('A', "Artwork & motion", "F4"),
    ('F', "Focus", "F9"),
    ('D', "All commands", "Ctrl K"),
    ('S', "Project chats", "F6"),
];

pub(in crate::tui::chat) fn guide_key(app: &mut App, c: char) {
    if !app.key_guide {
        return;
    }
    let c = c.to_ascii_uppercase();
    if !GUIDE.iter().any(|(key, _, _)| *key == c) {
        return;
    }
    app.key_guide = false;
    match c {
        'C' if app.input.is_empty()
            && !app.work_pending()
            && !app.has_pending_cast_confirmation() =>
        {
            app.insert_char('/')
        }
        'H' => app.pick_agent(),
        'S' => {
            super::home::show_rail(app);
        }
        'G' => app.browser.browse_projects(),
        'R' => app.open_collection(0),
        'A' => app.open_gallery(),
        'F' => app.focus_chat = !app.focus_chat,
        'D' => app.toggle_help(),
        _ => {}
    }
}

pub(super) fn guide(f: &mut Frame, app: &mut App, area: Rect) {
    app.chat_hits.clear();
    let w = area.width.min(72);
    let h = area.height.saturating_sub(2).clamp(5, 17);
    let r = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    f.buffer_mut()
        .set_style(area, Style::default().add_modifier(Modifier::DIM));
    panel(f, r);
    if w < 28 || h < 8 {
        f.render_widget(
            Paragraph::new("F1  Esc Back\nF2 GitHub\nF3 Sessions\nF4 Art\nF6 Chats\nF9 Focus"),
            r.inner(Margin::new(1, 1)),
        );
        return;
    }
    let title = if w >= 30 {
        "Keyboard shortcuts"
    } else {
        "Shortcuts"
    };
    f.buffer_mut()
        .set_string(r.x + 2, r.y + 1, title, ink().bold());
    button(
        f,
        app,
        (r.right() - 7, r.y + 1),
        "Esc",
        "",
        ChatAction::Key(K::Esc),
    );
    let cols = if w >= 56 || h < 12 { 2 } else { 1 };
    let cw = w / cols;
    let step = if cols == 2 && h >= 15 { 2 } else { 1 };
    let top = r.y + if h >= 14 { 4 } else { 3 };
    if h >= 14 {
        f.buffer_mut().set_stringn(
            r.x + 2,
            r.y + 2,
            if app.home.enabled {
                "Tab  Tools   ← →  Move   Enter  Open   Esc  Back   F5  Menu"
            } else {
                "Hover to copy   Drag + Ctrl C   Shift F7 Terminal"
            },
            (w - 4) as usize,
            dim(),
        );
    }
    for (i, &(c, title, key)) in GUIDE.iter().enumerate() {
        let x = r.x + 1 + i as u16 % cols * cw;
        let y = top + i as u16 / cols * step;
        let title = if c == 'F' && app.focus_chat {
            "Exit Focus"
        } else {
            title
        };
        let enabled = match c {
            'C' => {
                app.input.is_empty() && !app.work_pending() && !app.has_pending_cast_confirmation()
            }
            'H' => app.can_pick_agent() && !app.agents.is_empty(),
            'A' => app.can_pick_agent(),
            _ => true,
        };
        let name = truncate_for_width(title, usize::from(cw - 6));
        let end = button(f, app, (x, y), &c.to_string(), &name, ChatAction::Guide(c));
        let pos = x + cw - 3 - key.width() as u16;
        if pos > end {
            f.buffer_mut().set_string(pos, y, key, dim());
        }
        if !enabled {
            app.chat_hits.pop();
            f.buffer_mut().set_style(
                Rect::new(x, y, cw - 2, 1),
                Style::default().add_modifier(Modifier::DIM),
            );
        }
    }
    if h >= 16 && w >= 56 {
        f.buffer_mut().set_string(
            r.x + 2,
            r.bottom() - 2,
            "Enter Send   Ctrl J New line   PgUp/PgDn Scroll",
            dim(),
        );
    }
}
