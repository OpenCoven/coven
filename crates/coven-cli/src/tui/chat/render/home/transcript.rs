//! Reuse the native transcript's markdown parser, including incremental code
//! highlighting. Lay out complete cards before slicing so scrolling a very
//! tall reply never redraws its top or bottom edge in the middle of the text.
use super::super::{
    agent_rows, agent_segment, compact_codex_startup, visible_message, MarkdownState,
};
use super::{author, graphics::Graphics, name, tone};
use crate::tui::chat::app::{App, MessageRole};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    Frame,
};
use std::borrow::Cow;

use crate::theme::home::{mix as blend, BG, INK, SENT, SUBTLE as DIM, SURFACE as REPLY};
enum Kind {
    Sent,
    Reply {
        sender: String,
        portrait: Option<usize>,
    },
    Notice,
}

struct Card {
    kind: Kind,
    copy: Vec<(std::ops::Range<usize>, usize, bool)>,
    lines: Vec<Line<'static>>,
    width: u16,
}

impl Card {
    fn sent(text: &str, width: u16, focus: bool) -> Self {
        let limit = if focus {
            usize::from(width.saturating_sub(9).max(1))
        } else {
            usize::from(width.saturating_sub(11).clamp(1, 72))
        };
        let mut lines = Vec::new();
        let mut copy = Vec::new();
        for line in text.split('\n') {
            let start = lines.len();
            lines.extend(
                textwrap::wrap(line, limit)
                    .into_iter()
                    .map(|s| Line::styled(s.into_owned(), Style::default().fg(INK))),
            );
            copy.push((start..lines.len(), 0, false));
        }
        let longest = lines.iter().map(Line::width).max().unwrap_or(0).max(2);
        Self {
            kind: Kind::Sent,
            copy,
            lines,
            width: if focus {
                width
            } else {
                (longest + 9).min(usize::from(width)) as u16
            },
        }
    }

    fn reply(sender: &str, text: &str, portrait: Option<usize>, width: u16) -> Self {
        let mut lines = Vec::new();
        let mut copy = Vec::new();
        agent_rows(
            &mut lines,
            text,
            usize::from(width.saturating_sub(4).max(6)),
            |r, n, c| copy.push((r, n, c)),
        );
        Self {
            kind: Kind::Reply {
                sender: sender.to_owned(),
                portrait,
            },
            copy,
            lines,
            width,
        }
    }

    fn notice(text: &str, system: bool, width: u16) -> Self {
        let style = Style::default().fg(if system { INK } else { DIM });
        let mut lines = Vec::new();
        let mut copy = Vec::new();
        for line in text.lines() {
            let start = lines.len();
            for part in textwrap::wrap(line, usize::from(width - 4)) {
                let prefix = if lines.is_empty() && system {
                    "✱ "
                } else {
                    "  "
                };
                lines.push(Line::styled(format!("{prefix}{part}"), style));
            }
            copy.push((start..lines.len(), 2, false));
        }
        Self {
            kind: Kind::Notice,
            copy,
            lines,
            width,
        }
    }

    fn height(&self) -> usize {
        self.lines.len()
            + match self.kind {
                Kind::Sent => 2,
                Kind::Reply { .. } => 4,
                Kind::Notice => 0,
            }
    }

    fn register(&self, map: &mut crate::tui::chat::selection::TextMap, area: Rect, skip: usize) {
        let (pad, header) = match self.kind {
            Kind::Sent => (7, 1),
            Kind::Reply { .. } => (2, 3),
            Kind::Notice => (1, 0),
        };
        let start = skip.saturating_sub(header);
        let end = (skip + usize::from(area.height)).saturating_sub(header);
        let first = self
            .copy
            .partition_point(|(range, _, _)| range.end <= start);
        for (range, gutter, code) in &self.copy[first..] {
            if range.start >= end {
                break;
            }
            let visible = start.max(range.start)..end.min(range.end);
            let y = area.y + (visible.start + header - skip) as u16;
            let parts = self.lines[visible]
                .iter()
                .map(|line| {
                    let text = line.to_string();
                    text.chars()
                        .skip(*gutter)
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect::<Vec<_>>();
            let left = pad + *gutter as u16;
            map.wrapped(
                area.x,
                Rect::new(
                    area.right() - self.width + left,
                    y,
                    self.width.saturating_sub(left + 1),
                    1,
                ),
                &parts,
                *code,
            );
        }
    }

    fn draw(&self, buf: &mut Buffer, area: Rect, skip: usize, graphics: &mut Graphics) {
        let x = area.right() - self.width;
        let mut portrait_box = None;
        let end = area.right() - 1;
        // A clipped card must never manufacture a new top or bottom edge.
        let painted = match self.kind {
            Kind::Reply {
                portrait: Some(i), ..
            } if skip == 0 && self.height() == usize::from(area.height) && area.height <= 12 => {
                graphics.skin(
                    i,
                    "reply",
                    "plate",
                    Rect::new(x, area.y, self.width, area.height),
                )
            }
            _ => false,
        };
        if !painted && !matches!(self.kind, Kind::Notice) {
            graphics.frame(Rect::new(x, area.y, self.width, area.height), BG);
        }
        for y in area.top()..area.bottom() {
            let row = skip + usize::from(y - area.y);
            let (pad, top) = match self.kind {
                Kind::Sent => {
                    face(buf, x, end, y, row, self.height(), None);
                    if row == 1 {
                        buf.set_string(x + 2, y, "You", Style::default().fg(DIM).bold());
                    }
                    (7, 1)
                }
                Kind::Reply {
                    ref sender,
                    portrait,
                } => {
                    let accent = portrait.map(tone).unwrap_or(DIM);
                    if !painted {
                        face(buf, x, end, y, row, self.height(), Some(accent));
                    }
                    if row == 1 {
                        let mut pos = x + 2;
                        if let Some(id) = portrait {
                            let label = name(id);
                            if self.width >= 28 && y + 1 < area.bottom() {
                                portrait_box = Some((Rect::new(pos, y, 4, 2), id));
                                pos += 5;
                            }
                            let cells = buf.set_stringn(
                                pos,
                                y,
                                label,
                                usize::from(end - pos - 1),
                                Style::default().fg(INK).bold(),
                            );
                            pos = cells.0.saturating_add(2).min(end - 1);
                        }
                        buf.set_stringn(
                            pos,
                            y,
                            sender,
                            usize::from(end - pos - 1),
                            Style::default().fg(if portrait.is_some() { DIM } else { INK }),
                        );
                    }
                    (2, 3)
                }
                Kind::Notice => (1, 0),
            };
            if let Some(line) = row.checked_sub(top).and_then(|i| self.lines.get(i)) {
                buf.set_line(x + pad, y, line, self.width - pad - 1);
            }
        }
        if let Some((bounds, id)) = portrait_box {
            if !graphics.layered()
                || !graphics.push(super::tile(id, "reply-avatar", "idle", false), bounds)
            {
                graphics.avatar(buf, bounds, id)
            }
        }
    }
}

// Header stipple stays in the reserved margin and never obscures text.
fn face(
    buf: &mut Buffer,
    left: u16,
    right: u16,
    y: u16,
    row: usize,
    height: usize,
    accent: Option<Color>,
) {
    let reach = ((right - left) / 2).clamp(1, 30);
    let last = row + 1 == height;
    for x in left..=right {
        let d = right - x;
        let fill = match accent {
            Some(color) => blend(REPLY, color, 12 * reach.saturating_sub(d) / reach),
            None => SENT,
        };
        let cell = &mut buf[(x, y)];
        let side = x == left || x == right;
        let coverage = match (side, row == 0 || last) {
            (true, true) => 10,
            (true, false) | (false, true) => 50,
            _ => 100,
        };
        cell.set_bg(blend(BG, fill, coverage));
        if row == 0 || last {
            let symbol = match (x == left, x == right, last) {
                (true, _, false) => "╭",
                (true, _, true) => "╰",
                (_, true, false) => "╮",
                (_, true, true) => "╯",
                _ => "─",
            };
            cell.set_symbol(symbol).set_fg(blend(
                if accent.is_some() { REPLY } else { SENT },
                accent.unwrap_or(DIM),
                16,
            ));
        } else if x == left || x == right {
            cell.set_symbol("│").set_fg(blend(
                if accent.is_some() { REPLY } else { SENT },
                accent.unwrap_or(DIM),
                16,
            ));
        } else if (1..=2).contains(&row) && d < reach && x - left >= 24 {
            if let Some(color) = accent {
                let path = ["⢀", "⣀", "⡤", "⠊", "⠉", "⠑", "⢄", "⣀"];
                cell.set_symbol(path[(usize::from(d) + row * 2) % path.len()])
                    .set_fg(blend(fill, color, 28 * (reach - d) / reach));
            }
        }
    }
}

// Keep a single provisional reply. Only complete source lines commit
// parser state. The last partial line and open-fence marker are disposable.
#[derive(Default)]
struct Stream {
    text: String,
    stable_bytes: usize,
    stable_lines: usize,
    stable_copies: usize,
    parser: MarkdownState,
    card: Option<Card>,
}

impl Stream {
    fn update(&mut self, sender: &str, text: &str, portrait: Option<usize>, width: u16) -> Card {
        let mut card = self
            .card
            .take()
            .unwrap_or_else(|| Card::reply(sender, "", portrait, width));
        if let Kind::Reply {
            sender: label,
            portrait: face,
        } = &mut card.kind
        {
            if label != sender {
                sender.clone_into(label)
            }
            *face = portrait;
        }
        if self.text == text {
            return card;
        }
        if !text.starts_with(&self.text[..self.stable_bytes]) {
            self.stable_bytes = 0;
            self.stable_lines = 0;
            self.stable_copies = 0;
            self.parser = MarkdownState::default();
        }
        let wrap = usize::from(width.saturating_sub(4).max(6));
        card.lines.truncate(self.stable_lines);
        card.copy.truncate(self.stable_copies);
        self.text.truncate(self.stable_bytes);
        let tail = &text[self.stable_bytes..];
        self.text.push_str(tail);
        if let Some(end) = tail.rfind('\n') {
            agent_segment(
                &mut card.lines,
                &tail[..=end],
                wrap,
                |r, n, c| card.copy.push((r, n, c)),
                &mut self.parser,
                false,
            );
            self.stable_bytes += end + 1;
            self.stable_lines = card.lines.len();
            self.stable_copies = card.copy.len();
        }
        let mut provisional = self.parser;
        agent_segment(
            &mut card.lines,
            &text[self.stable_bytes..],
            wrap,
            |r, n, c| card.copy.push((r, n, c)),
            &mut provisional,
            true,
        );
        card
    }
}

// The immutable prefix is laid out once. Start at the tail on first paint
// and after a resize. Older pages are materialized only on scrollback.
#[derive(Default)]
pub(in crate::tui::chat) struct Transcript {
    shape: (u16, bool, bool, bool),
    first: usize,
    processed: usize,
    stream: Stream,
    cards: std::collections::VecDeque<Card>,
    height: usize,
}
impl Transcript {
    fn append(&mut self, card: Card, front: bool) {
        self.height += card.height() + usize::from(self.shape.1 && !self.cards.is_empty());
        if front {
            self.cards.push_front(card)
        } else {
            self.cards.push_back(card)
        }
    }
    fn pop(&mut self) -> Option<Card> {
        let card = self.cards.pop_back()?;
        self.height -= card.height() + usize::from(self.shape.1 && !self.cards.is_empty());
        Some(card)
    }
    pub(in crate::tui::chat) fn invalidate_last(&mut self, count: usize) {
        if self.processed == count && count > 0 {
            self.pop();
            self.processed -= 1;
        }
    }
}
fn message(app: &App, i: usize, width: u16) -> Option<Card> {
    let m = &app.messages[i];
    if !visible_message(app, m) {
        return None;
    }
    Some(match m.role {
        MessageRole::User => Card::sent(&m.content, width, app.focus_chat),
        MessageRole::Agent => {
            let body = if !app.show_diagnostics && m.sender.eq_ignore_ascii_case("codex") {
                compact_codex_startup(&m.content)
            } else {
                Cow::Borrowed(m.content.as_str())
            };
            Card::reply(&m.sender, &body, author(app, i), width)
        }
        MessageRole::System | MessageRole::Tool => {
            Card::notice(&m.content, matches!(m.role, MessageRole::System), width)
        }
    })
}

pub(super) fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    if area.width < 16 || area.height == 0 {
        return;
    }
    let shape = (
        area.width,
        area.height >= 15,
        app.show_diagnostics,
        app.focus_chat,
    );
    let visible = usize::from(area.height);
    let mut layout = std::mem::take(&mut app.transcript);
    let count = app.messages.len();
    let follow = app.scroll_offset >= app.last_bottom;
    if layout.shape != shape
        || layout.processed > count
        || (follow && (layout.cards.len() > 256 || layout.height > 32768 && layout.cards.len() > 1))
    {
        let first = if follow {
            count.saturating_sub(64)
        } else {
            layout.first.min(count)
        };
        layout = Transcript {
            shape,
            first,
            processed: first,
            ..Default::default()
        };
    }
    for i in layout.processed..count {
        if let Some(card) = message(app, i, area.width) {
            layout.append(card, false)
        }
    }
    layout.processed = count;
    let live = app.is_responding && !app.partial_reply.is_empty();
    if live {
        let card = layout.stream.update(
            app.active_agent_label(),
            &app.partial_reply,
            author(app, count),
            area.width,
        );
        layout.append(card, false);
    } else {
        layout.stream = Stream::default();
    }
    let mut scroll = app.scroll_offset;
    // Prepend enough rows for the previous page while keeping the current
    // row under the pointer. Never walk the whole history just to follow.
    while layout.first > 0 && (layout.height < visible * 2 || (!follow && scroll < visible)) {
        layout.first -= 1;
        if let Some(card) = message(app, layout.first, area.width) {
            let before = layout.height;
            layout.append(card, true);
            scroll = scroll.saturating_add(layout.height - before);
        }
    }
    let bottom = layout.height.saturating_sub(visible);
    scroll = if follow { bottom } else { scroll.min(bottom) };
    let mut end = layout.height.max(visible);
    for card in layout.cards.iter().rev() {
        if end <= scroll {
            break;
        }
        let start = end - card.height();
        if start < scroll + visible {
            let top = start.saturating_sub(scroll);
            let height = (end - scroll).min(visible) - top;
            let clip = Rect::new(area.x, area.y + top as u16, area.width, height as u16);
            let skip = scroll.saturating_sub(start);
            card.draw(f.buffer_mut(), clip, skip, &mut app.home.graphics);
            card.register(&mut app.copy_map, clip, skip);
        }
        end = start.saturating_sub(usize::from(shape.1));
    }
    if live {
        layout.stream.card = layout.pop();
    }
    app.transcript = layout;
    app.scroll_offset = scroll;
    app.last_bottom = bottom;
    if scroll < bottom {
        let label = if area.width >= 52 {
            " ↓ PgDn · newer messages "
        } else {
            " ↓ PgDn "
        };
        let w = unicode_width::UnicodeWidthStr::width(label) as u16;
        let r = Rect::new(area.right() - w, area.bottom() - 1, w, 1);
        f.render_widget(Line::styled(label, Style::default().fg(INK).bg(SENT)), r);
        app.copy_map.exclude(r);
        app.chat_hits.push((
            r,
            super::super::ChatAction::Key(crossterm::event::KeyCode::PageDown),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn focus_wraps_long_prompts_only_at_the_pane_edge() {
        let text = "a".repeat(190);
        let card = Card::sent(&text, 200, true);
        assert_eq!((card.width, card.lines.len()), (200, 1));
        assert_eq!(Card::sent(&text, 200, false).lines.len(), 3);
    }

    #[test]
    fn sent_cards_fit_and_keep_the_last_wrapped_line() {
        let area = Rect::new(3, 2, 27, 6);
        let mut buf = Buffer::empty(area);
        let card = Card::sent("a wide 🦉 message for the last row\nEND", area.width, false);
        assert!(card.lines.len() >= 3);
        card.draw(
            &mut buf,
            Rect::new(3, 2, 27, 2),
            card.height() - 2,
            &mut Graphics::default(),
        );
        assert_eq!(buf[(area.right() - card.width + 7, area.y)].symbol(), "E");
    }
    #[test]
    fn scrollback_preserves_content_without_a_repeated_header() {
        let card = Card::reply("Codex", "first\nsecond\nthird", Some(0), 36);
        let area = Rect::new(2, 3, 36, 2);
        let mut buf = Buffer::empty(area);
        card.draw(&mut buf, area, 4, &mut Graphics::default());
        assert_eq!(buf[(6, 3)].symbol(), "s");
        assert_eq!(buf[(6, 4)].symbol(), "t");
    }

    #[test]
    fn every_stream_split_and_retraction_matches_fresh_markdown_and_copy_map() {
        let source = "## Heading\n\n```rust\n/* A\ncomment */ let x = 42;\n```\n\n- Café 界\n> End";
        for width in [23, 48, 105] {
            let mut stream = Stream::default();
            for end in source.char_indices().map(|(i, _)| i).chain([
                source.len(),
                4,
                12,
                source.len(),
                source.len(),
                0,
            ]) {
                let text = &source[..end];
                let actual = stream.update("claude", text, None, width);
                let fresh = Card::reply("claude", text, None, width);
                assert_eq!(actual.lines, fresh.lines, "split at {end}");
                assert_eq!(actual.copy, fresh.copy);
                stream.card = Some(actual);
            }
        }
    }
}
