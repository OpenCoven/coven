//! Renderers register only content, excluding chrome, decoration and neighboring panes.
//! Pointer motion arms a single delayed copy. A repaint alone can never arm it.
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
    MouseButton, MouseEventKind,
};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    Frame,
};
use std::sync::Arc;
use std::{
    sync::mpsc::{Receiver, TryRecvError},
    time::{Duration, Instant},
};
use unicode_width::UnicodeWidthStr;

const DWELL: Duration = Duration::from_millis(650);

#[derive(Clone, Default)]
pub(super) struct TextMap {
    pub(super) managed: bool,
    fields: Vec<Field>,
}

#[derive(Clone, PartialEq, Eq)]
struct Field {
    area: Rect,
    pane: u16,
    text: Arc<str>,
    full: Option<Arc<str>>,
    wrap_separator: &'static str,
}

impl TextMap {
    pub fn clear(&mut self) {
        self.fields.clear();
        self.managed = false;
    }
    pub fn exclude(&mut self, r: Rect) {
        self.fields.retain(|field| !field.area.intersects(r));
    }
    pub fn wrapped(&mut self, pane: u16, mut area: Rect, parts: &[String], code: bool) {
        if !code && parts.len() == 1 {
            let line = &parts[0];
            if line.trim_start().starts_with('|')
                && line.matches('|').count() > 1
                && !line.contains("\\|")
            {
                if !line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' ')) {
                    self.cells(pane, area, line, "|");
                }
                return;
            }
        }
        let separator = if code { "" } else { " " };
        let full = (parts.len() > 1).then(|| Arc::<str>::from(parts.join(separator)));
        for part in parts {
            self.register(pane, area, part, full.clone(), separator);
            area.y += 1;
        }
    }
    pub fn markdown(&mut self, pane: u16, mut area: Rect, line: &ratatui::text::Line<'_>) {
        let text = line.to_string();
        if text.chars().all(|c| matches!(c, '─' | '┼' | '╰' | ' ')) {
            return;
        }
        let body = ["│ ", "┊ ", "• "]
            .iter()
            .find_map(|prefix| text.strip_prefix(prefix))
            .unwrap_or(&text);
        let skip = (text.width() - body.width()) as u16;
        area.x += skip;
        area.width = area.width.saturating_sub(skip);
        if text.starts_with("│ ") || text.starts_with("┊ ") {
            self.add(pane, area, body);
            return;
        }
        self.cells(pane, area, body, " │ ");
    }
    fn cells(&mut self, pane: u16, mut area: Rect, body: &str, divider: &str) {
        for cell in body.split(divider) {
            let padding = (cell.width() - cell.trim_start().width()) as u16;
            let mut hit = area;
            hit.x = hit.x.saturating_add(padding);
            hit.width = hit.width.saturating_sub(padding);
            self.add(pane, hit, cell.trim());
            let n = (cell.width() + divider.width()).min(u16::MAX as usize) as u16;
            area.x = area.x.saturating_add(n);
            area.width = area.width.saturating_sub(n);
        }
    }
    pub fn add(&mut self, pane: u16, area: Rect, text: &str) {
        self.value(pane, area, text, text);
    }
    pub fn value(&mut self, pane: u16, area: Rect, visible: &str, full: &str) {
        self.register(
            pane,
            area,
            visible,
            (visible != full).then(|| full.into()),
            "",
        );
    }
    pub(super) fn register(
        &mut self,
        pane: u16,
        mut area: Rect,
        visible: &str,
        full: Option<Arc<str>>,
        wrap_separator: &'static str,
    ) {
        if area.is_empty() || visible.trim().is_empty() {
            return;
        }
        let width = visible.width();
        if width == 0 || width > usize::from(area.width) {
            return;
        }
        area.width = width as u16;
        area.height = 1;
        self.fields.push(Field {
            pane,
            area,
            text: visible.into(),
            full,
            wrap_separator,
        });
    }
    fn at(&self, (y, x): Point) -> Option<&Field> {
        self.fields
            .iter()
            .rev()
            .find(|f| f.area.contains((x, y).into()))
    }

    fn select(&self, start: Point, end: Point) -> (String, Vec<Rect>) {
        use unicode_segmentation::UnicodeSegmentation;
        let (first, last) = (start.min(end), start.max(end));
        let mut text = String::new();
        let mut marks = Vec::new();
        // A drag can start inside a gutter. Choose the nearest text on its row.
        let pane = self
            .fields
            .iter()
            .min_by_key(|f| {
                let a = f.area;
                (
                    a.y.abs_diff(start.0),
                    a.x.saturating_sub(start.1) + start.1.saturating_sub(a.right() - 1),
                )
            })
            .map(|f| f.pane);
        let mut rows: Vec<_> = self
            .fields
            .iter()
            .filter(|f| Some(f.pane) == pane && (first.0..=last.0).contains(&f.area.y))
            .collect();
        rows.sort_by_key(|f| (f.area.y, f.area.x));
        let mut prev: Option<&Field> = None;
        for field in rows {
            let a = field.area;
            let mut x = a.x;
            let mut left = None;
            for g in field.text.graphemes(true) {
                let next = x.saturating_add(g.width() as u16);
                if (a.y, x) > last {
                    break;
                }
                if (a.y, next) > first {
                    if left.is_none() {
                        left = Some(x);
                        if let Some(previous) = prev {
                            // Only soft wraps share the same allocation.
                            if previous
                                .full
                                .as_ref()
                                .zip(field.full.as_ref())
                                .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
                            {
                                text.push_str(field.wrap_separator);
                            } else {
                                text.push(if previous.area.y == a.y { '\t' } else { '\n' });
                            }
                        }
                        prev = Some(field);
                    }
                    text.push_str(g);
                }
                x = next;
            }
            if let Some(l) = left {
                marks.push(Rect::new(l, a.y, x - l, 1));
            }
        }
        (text, marks)
    }
}

struct Hover {
    field: Field,
    until: Option<Instant>,
}

type Point = (u16, u16); // row, column in reading order
#[derive(Default)]
pub(super) struct Selection {
    anchor: Option<Point>,
    end: Option<Point>,
    snapshot: Option<Buffer>,
    frozen: Option<TextMap>,
    marks: Vec<Rect>,
    hover: Option<Hover>,
    unfocused: bool,
    text: String,
    native: bool,
    copying: Option<Receiver<&'static str>>,
    notice: Option<(&'static str, Instant)>,
}

impl Selection {
    fn clear(&mut self) {
        self.anchor = None;
        self.end = None;
        self.snapshot = None;
        self.frozen = None;
        self.hover = None;
        self.marks.clear();
        self.text.clear();
        self.notice = None;
    }
    pub(super) fn handle(&mut self, event: &Event, map: &TextMap) -> std::io::Result<bool> {
        match event {
            Event::Mouse(mouse) if !self.native => {
                let point = (mouse.row, mouse.column);
                match mouse.kind {
                    MouseEventKind::Moved if !self.unfocused && self.anchor.is_none() => {
                        let target = map.at(point);
                        if self.hover.as_ref().is_some_and(|h| h.until.is_some())
                            || self.hover.as_ref().map(|h| &h.field) != target
                        {
                            self.hover = target.map(|field| Hover {
                                field: field.clone(),
                                until: Some(Instant::now() + DWELL),
                            });
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.clear();
                        self.anchor = Some(point);
                    }
                    MouseEventKind::Drag(MouseButton::Left)
                    | MouseEventKind::Up(MouseButton::Left) => {
                        if mouse.kind == MouseEventKind::Up(MouseButton::Left) && self.end.is_none()
                        {
                            self.anchor = None;
                        } else if let Some(start) = self.anchor {
                            self.end = Some(point);
                            let frozen = self.frozen.get_or_insert_with(|| map.clone());
                            (self.text, self.marks) = frozen.select(start, point);
                            return Ok(true);
                        }
                    }
                    MouseEventKind::ScrollDown | MouseEventKind::ScrollUp => self.clear(),
                    MouseEventKind::Down(_) => self.hover = None,
                    _ => {}
                }
            }
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if k.code == KeyCode::F(7) && k.modifiers == KeyModifiers::SHIFT {
                    self.clear();
                    if self.native {
                        crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
                    } else {
                        crossterm::execute!(std::io::stdout(), DisableMouseCapture)?;
                    }
                    self.native = !self.native;
                    return Ok(true);
                }
                if self.end.is_some() {
                    if k.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(k.code, KeyCode::Char('c' | 'C') | KeyCode::Insert)
                    {
                        if self.copying.is_none() {
                            self.copying =
                                Some(super::browser::copy_text(self.text.as_str().into()));
                        }
                        self.clear();
                        return Ok(true);
                    }
                    if k.code == KeyCode::Esc {
                        self.clear();
                        return Ok(true);
                    }
                }
                self.clear();
            }
            Event::FocusLost => {
                self.unfocused = true;
                self.hover = None;
            }
            Event::FocusGained => self.unfocused = false,
            Event::Resize(..) | Event::Paste(_) => self.clear(),
            _ => {}
        }
        Ok(false)
    }

    pub(super) fn wait(&self, wait: Option<Duration>) -> Option<Duration> {
        let deadline = if self.copying.is_some() {
            Some(Duration::from_millis(40))
        } else {
            self.notice
                .map(|(_, until)| until.saturating_duration_since(Instant::now()))
        };
        let hover = self
            .hover
            .as_ref()
            .and_then(|h| h.until)
            .map(|t| t.saturating_duration_since(Instant::now()));
        deadline.into_iter().chain(wait).chain(hover).min()
    }
    fn due(&mut self, map: &TextMap, now: Instant) -> Option<Arc<str>> {
        let hover = self.hover.as_mut()?;
        if hover.until.is_none_or(|t| now < t) {
            return None;
        }
        hover.until = None;
        let field = &hover.field;
        if map.at((field.area.y, field.area.x)) != Some(field) || self.copying.is_some() {
            return None;
        }
        Some(field.full.as_ref().unwrap_or(&field.text).clone())
    }
    pub(super) fn poll(&mut self, map: &TextMap) -> bool {
        if let Some(text) = self.due(map, Instant::now()) {
            self.copying = Some(super::browser::copy_text(text));
        }
        if let Some(rx) = &self.copying {
            let message = match rx.try_recv() {
                Ok(message) => message,
                Err(TryRecvError::Empty) => return false,
                Err(TryRecvError::Disconnected) => "Clipboard unavailable",
            };
            self.copying = None;
            self.notice = Some((message, Instant::now() + Duration::from_secs(2)));
            return true;
        }
        if self
            .notice
            .is_some_and(|(_, until)| Instant::now() >= until)
        {
            self.notice = None;
            return true;
        }
        false
    }
    pub(super) fn paint(&mut self, f: &mut Frame, rail: Rect) {
        let area = f.area();
        if area.is_empty() {
            return;
        }
        let buf = f.buffer_mut();
        let style = Style::default().add_modifier(Modifier::REVERSED);
        let label = if let (Some(start), Some(end)) = (self.anchor, self.end) {
            let original = self.snapshot.get_or_insert_with(|| buf.clone());
            if original.area != area {
                self.clear();
                return;
            }
            // The application continues polling events underneath the frozen frame.
            buf.clone_from(original);
            if self
                .frozen
                .as_ref()
                .is_some_and(|map| !map.managed && map.fields.is_empty())
            {
                self.text = highlight(buf, rail, start, end);
            } else {
                for mark in &self.marks {
                    buf.set_style(*mark, style);
                }
            }
            " Ctrl C Copy · Esc Clear "
        } else if self.native {
            " Terminal selection · Shift+F7 Resume mouse "
        } else if let Some((msg, _)) = self.notice {
            msg
        } else {
            return;
        };
        let width = area.width.min(label.width() as u16);
        let y = if self.end.is_some_and(|(y, _)| y == area.bottom() - 1) {
            area.y
        } else {
            area.bottom() - 1
        };
        buf.set_stringn(area.right() - width, y, label, usize::from(width), style);
    }
}

fn highlight(buf: &mut Buffer, rail: Rect, start: Point, end: Point) -> String {
    let area = buf.area;
    if area.is_empty() {
        return String::new();
    }
    let (mut left, mut right) = (area.x, area.right());
    if !rail.is_empty() {
        if start.1 < rail.right() {
            right = rail.right().min(right)
        } else {
            left = rail.right().max(left)
        }
    }
    if left >= right {
        return String::new();
    }
    let clamp = |(y, x): Point| (y.clamp(area.y, area.bottom() - 1), x.clamp(left, right - 1));
    let (first, last) = (clamp(start.min(end)), clamp(start.max(end)));
    let mut text = String::new();
    for y in first.0..=last.0 {
        let from = if y == first.0 { first.1 } else { left };
        let to = if y == last.0 { last.1 } else { right - 1 };
        if y != first.0 {
            text.push('\n')
        }
        let mut x = left;
        while x <= to {
            let cell = &mut buf[(x, y)];
            let next = x.saturating_add(cell.symbol().width().max(1) as u16);
            if next > from
                && !matches!(
                    cell.symbol().chars().next(),
                    Some('\u{2500}'..='\u{259f}' | '\u{2800}'..='\u{28ff}')
                )
            {
                text.push_str(cell.symbol());
                cell.modifier.toggle(Modifier::REVERSED);
            }
            x = next;
        }
        text.truncate(text.trim_end_matches(' ').len());
    }
    text.trim_matches('\n').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn copy_excludes_chat_rail_and_frame_and_handles_wide_cells_in_reverse() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 2));
        buf.set_string(0, 0, "rail│雨abc │", Style::default());
        buf.set_string(0, 1, "rail│  café│", Style::default());
        assert_eq!(
            highlight(&mut buf, Rect::new(0, 0, 4, 2), (1, 10), (0, 6)),
            "雨abc\n  café"
        );
        assert_eq!(highlight(&mut buf, Rect::default(), (0, 5), (0, 6)), "雨");
        assert_eq!(highlight(&mut buf, Rect::default(), (0, 0), (0, 3)), "rail");
    }

    #[test]
    fn escape_clears_selection_before_interrupt_and_resize_discards_it() {
        let mut selection = Selection {
            anchor: Some((0, 0)),
            end: Some((0, 1)),
            ..Default::default()
        };
        let escape = Event::Key(KeyCode::Esc.into());
        assert!(selection.handle(&escape, &TextMap::default()).unwrap());
        assert!(!selection.handle(&escape, &TextMap::default()).unwrap());
        selection.end = Some((1, 2));
        assert!(!selection
            .handle(&Event::Resize(10, 10), &TextMap::default())
            .unwrap());
        assert!(selection.end.is_none());
    }

    fn mouse(kind: MouseEventKind, x: u16, y: u16) -> Event {
        Event::Mouse(crossterm::event::MouseEvent {
            kind,
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn hover_requires_stable_content_and_only_copies_once() {
        let mut map = TextMap::default();
        map.value(0, Rect::new(3, 1, 4, 1), "abc…", "abcdef");
        let mut selection = Selection::default();
        let motion = mouse(MouseEventKind::Moved, 4, 1);
        selection.handle(&motion, &map).unwrap();
        let due = selection.hover.as_ref().unwrap().until.unwrap();
        assert!(selection.due(&map, due - DWELL).is_none());
        assert_eq!(selection.due(&map, due).as_deref(), Some("abcdef"));
        selection.handle(&motion, &map).unwrap();
        assert!(selection.due(&map, due + DWELL).is_none());
        for cancel in [
            mouse(MouseEventKind::Moved, 7, 1),
            Event::FocusLost,
            Event::Resize(30, 20),
        ] {
            selection.clear();
            selection.handle(&motion, &map).unwrap();
            selection.handle(&cancel, &map).unwrap();
            assert!(selection.hover.is_none());
            selection.handle(&Event::FocusGained, &map).unwrap();
        }
        selection.handle(&motion, &map).unwrap();
        map.clear();
        map.add(0, Rect::new(3, 1, 4, 1), "next");
        assert!(selection.due(&map, Instant::now() + DWELL).is_none());
    }

    #[test]
    fn table_cells_copy_without_rules_or_padding() {
        let mut map = TextMap::default();
        let row = |y| Rect::new(0, y, 30, 1);
        map.wrapped(0, row(0), &["| Name  | Count |".into()], false);
        map.wrapped(0, row(1), &["|:------|------:|".into()], false);
        map.markdown(0, row(2), &"  雨    │    42".into());
        assert!(map.at((0, 8)).is_none());
        assert!(map.at((1, 3)).is_none());
        assert_eq!(map.select((0, 0), (2, 25)).0, "Name\tCount\n雨\t42");
    }

    #[test]
    fn reverse_drag_freezes_content_joins_soft_wraps_and_ignores_other_panes() {
        let mut map = TextMap::default();
        map.add(0, Rect::new(0, 0, 4, 1), "rail");
        map.wrapped(
            6,
            Rect::new(6, 0, 12, 1),
            &["雨e\u{301}".into(), "text".into()],
            false,
        );
        map.markdown(6, Rect::new(4, 2, 18, 1), &"│   a │ b".into());
        let mut selection = Selection::default();
        let left = MouseButton::Left;
        selection
            .handle(&mouse(MouseEventKind::Down(left), 14, 2), &map)
            .unwrap();
        selection
            .handle(&mouse(MouseEventKind::Drag(left), 7, 1), &map)
            .unwrap();
        map.clear();
        selection
            .handle(&mouse(MouseEventKind::Up(left), 7, 0), &map)
            .unwrap();
        assert_eq!(selection.text, "雨e\u{301} text\n  a │ b");
        assert_eq!(selection.marks.len(), 3);
    }
}
