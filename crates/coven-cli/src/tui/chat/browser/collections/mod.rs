//! Collection navigation is local. Only explicit review crosses into the
//! existing session panel. A refresh discards every previous hit target.
mod catalog;
mod paint;
mod records;
mod shell;
use crate::store::SessionRecord;
use crate::theme;
use catalog::TABS;
use crossterm::event::KeyCode::{self, *};
use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::{layout::Rect, Frame};
use records::Record;
pub(super) use records::Snapshot;
pub(in crate::tui::chat) use records::{CHATS, CONNECTIONS, FAMILIARS};
use unicode_segmentation::UnicodeSegmentation;
type Row<'a> = &'a Record;

// Session review shares the catalog's visual primitives. Its actions stay
// in the browser so only the original session controller can dispatch them.
fn paint_region(f: &mut Frame, r: Rect, draw: impl FnOnce(&mut paint::Canvas)) -> Targets {
    let mut targets = Targets::default();
    let buf = f.buffer_mut();
    draw(&mut paint::Canvas {
        buf,
        targets: &mut targets,
        left: r.x.into(),
        w: r.width.into(),
        h: r.height.into(),
        top: r.y.into(),
        end: r.bottom().into(),
    });
    targets
}

pub(super) fn gutter(width: u16) -> u16 {
    if width >= 64 {
        2
    } else {
        1
    }
}

pub(super) fn review_header(
    f: &mut Frame,
    area: Rect,
    tabs: &[&str],
    tab: usize,
    phase: f32,
    hits: &mut Vec<(Rect, super::Hit)>,
) -> u16 {
    let mut y = 0;
    let targets = paint_region(f, area, |c| y = catalog::header(c, tabs, tab, 0.73 + phase));
    for (r, action) in targets.hits {
        let key = match action {
            Action::Key(key) => key,
            Action::View(i) => Char((b'1' + i as u8) as char),
            Action::OpenMenu => Char('.'),
            _ => continue,
        };
        hits.push((r, super::Hit::Key(key)));
    }
    y as u16
}

pub(super) fn review_card(f: &mut Frame, r: Rect) {
    paint_region(f, r, |c| paint::card(c, c.top, c.h));
}
pub(super) fn review_selection(f: &mut Frame, r: Rect) {
    paint_region(f, r, |c| c.selection(c.top, c.w, c.h, 0));
}
pub(super) fn finish_review(f: &mut Frame) {
    paint::adapt(f.buffer_mut(), theme::mode(), theme::appearance())
}

pub(super) fn snapshot(
    home: &std::path::Path,
    sessions: Option<Vec<SessionRecord>>,
    root: Option<&std::path::Path>,
) -> Snapshot {
    records::snapshot(home, root, sessions)
}
#[derive(Clone, Copy)]
enum Action {
    Key(KeyCode),
    Row(usize),
    View(usize),
    Menu(usize),
    Related,
    OpenMenu,
    Search,
}
#[derive(Default)]
struct Targets {
    frames: Vec<(Rect, ratatui::style::Color)>,
    copy_map: crate::tui::chat::selection::TextMap,
    detail_limit: usize,
    detail: Option<Rect>,
    hits: Vec<(Rect, Action)>,
}

impl Record {
    // The header animates even when the filter is unchanged. Normalize the
    // displayed fields once per snapshot, lazily on the first search.
    fn matches(&self, query: &str) -> bool {
        query.split_whitespace().all(|word| {
            self.search_text
                .get_or_init(|| {
                    let mut text = String::new();
                    for value in [
                        &self.title,
                        &self.subtitle,
                        &self.status,
                        &self.byline,
                        &self.time,
                        &self.quote.1,
                    ]
                    .into_iter()
                    .chain(self.meta.iter().chain(&self.body).map(|(_, s)| s))
                    {
                        text.push_str(value);
                        text.push(' ');
                    }
                    text.to_lowercase()
                })
                .contains(word)
        })
    }
}
#[derive(Default, Clone, Debug)]
struct Cursor {
    query: String,
    pos: usize,
}
#[derive(Default, PartialEq, Clone, Copy, Debug)]
enum Sheet {
    #[default]
    None,
    Keys,
    Menu,
}
#[derive(Default, Clone, Debug)]
struct Page {
    tab: usize,
    cursors: [Cursor; TABS.len()],
    review: bool,
    scroll: usize,
    focus: bool,
}
#[derive(Default)]
pub(super) struct Collections {
    pub(super) data: Snapshot,
    targets: Targets,
    selected: [Option<String>; TABS.len()],
    paused: bool,
    collapsed: bool,
    loading: bool,
    pub(super) close: bool,
    pub(super) refresh: bool,
    pub(super) projects: bool,
    pub(super) review: Option<String>,
    pub(super) chat: Option<(SessionRecord, usize)>,
    page: Page,
    sheet: Sheet,
    menu_idx: usize,
    search: Option<Cursor>,

    history: Vec<Page>,
}
impl Collections {
    pub(super) fn frames(&self) -> &[(Rect, ratatui::style::Color)] {
        &self.targets.frames
    }
    fn related(&self, row: &Record) -> Option<(usize, usize)> {
        let (tab, id) = row.link.as_ref()?;
        self.data
            .tabs
            .get(*tab)?
            .iter()
            .position(|r| r.id == *id)
            .map(|n| (*tab, n))
    }

    pub(super) fn animating(&self) -> bool {
        !self.paused && self.sheet == Sheet::None
    }
    pub(super) fn take_copy_map(&mut self, map: &mut crate::tui::chat::selection::TextMap) {
        if self.sheet == Sheet::None {
            std::mem::swap(map, &mut self.targets.copy_map);
        }
    }
    pub(super) fn render(&mut self, f: &mut Frame, phase: f32) {
        let mut targets = Targets::default();
        let area = f.area();
        let b = f.buffer_mut();
        b.set_style(
            area,
            ratatui::style::Style::new().fg(paint::INK).bg(paint::BG),
        );
        catalog::render(self, 0.73 + phase, area, b, &mut targets);
        paint::adapt(b, theme::mode(), theme::appearance());
        self.page.scroll = self.page.scroll.min(targets.detail_limit);
        self.targets = targets;
    }

    pub(super) fn begin(&mut self) {
        if !self.loading {
            self.selected = std::array::from_fn(|i| {
                let cursor = &self.page.cursors[i];
                let query = cursor.query.to_lowercase();
                self.data.tabs[i]
                    .iter()
                    .filter(|r| r.matches(&query))
                    .nth(cursor.pos)
                    .map(|r| r.id.clone())
            });
        }
        self.history.clear();
        self.data = Snapshot::default();
        self.loading = true;
        self.targets = Targets::default();
        self.page.scroll = 0;
    }

    pub(super) fn install(&mut self, snapshot: Option<Snapshot>) {
        self.loading = false;
        self.data = snapshot.unwrap_or_else(|| Snapshot {
            errors: [Some("Records unavailable"); TABS.len()],
            ..Default::default()
        });
        for (idx, cursor) in self.page.cursors.iter_mut().enumerate() {
            let pos = self.selected[idx].take().and_then(|id| {
                let query = cursor.query.to_lowercase();
                self.data.tabs[idx]
                    .iter()
                    .filter(|r| r.matches(&query))
                    .position(|r| r.id == id)
            });
            cursor.pos = pos.unwrap_or(0);
            if idx == self.page.tab && pos.is_none() {
                self.page.review = false;
            }
        }
        if let Some(saved) = self.search.as_mut() {
            saved.pos = 0;
        }
        self.targets = Targets::default();
    }

    pub(super) fn mouse(&mut self, mouse: MouseEvent) -> Option<KeyCode> {
        let point = (mouse.column, mouse.row).into();
        match mouse.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = mouse.kind == MouseEventKind::ScrollUp;
                if self.sheet == Sheet::None
                    && self.search.is_none()
                    && self.targets.detail_limit > 0
                    && self.targets.detail.is_some_and(|r| r.contains(point))
                {
                    return Some(Char(if up { '<' } else { '>' }));
                }
                return Some(if up { Up } else { Down });
            }
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return None,
        }
        let (_, action) = self
            .targets
            .hits
            .iter()
            .rev()
            .find(|(r, _)| r.contains(point))
            .copied()?;
        match action {
            Action::Key(k) => return Some(k),
            Action::Row(i) => self.pick(i),
            Action::View(i) => self.switch(i),
            Action::Menu(i) => {
                self.menu_idx = i;
                return Some(Enter);
            }
            Action::Related => self.go_link(),
            Action::OpenMenu => {
                self.menu_idx = self.page.tab;
                self.sheet = Sheet::Menu;
            }
            Action::Search if self.search.is_none() => return Some(Char('/')),
            Action::Search => {}
        }
        None
    }

    fn cursor(&self) -> &Cursor {
        &self.page.cursors[self.page.tab]
    }
    fn cursor_mut(&mut self) -> &mut Cursor {
        &mut self.page.cursors[self.page.tab]
    }
    fn rows(&self) -> Vec<Row<'_>> {
        let q = self.cursor().query.to_lowercase();
        self.data.tabs[self.page.tab]
            .iter()
            .filter(|r| r.matches(&q))
            .collect()
    }
    fn current(&self) -> Option<Row<'_>> {
        let q = self.cursor().query.to_lowercase();
        self.data.tabs[self.page.tab]
            .iter()
            .filter(|row| row.matches(&q))
            .nth(self.cursor().pos)
    }
    fn dismiss(&mut self) {
        self.sheet = Sheet::None;
        self.page.scroll = 0;
        self.targets = Targets::default();
        self.page.review = false;
        self.search = None;
    }
    pub(super) fn switch(&mut self, tab: usize) {
        self.dismiss();
        self.page.tab = tab % TABS.len();
        self.history.clear();
    }
    fn pick(&mut self, idx: usize) {
        if idx < self.rows().len() {
            self.cursor_mut().pos = idx;
            self.page.scroll = 0;
        }
    }
    fn go_link(&mut self) {
        if let Some((tab, pos)) = self.current().and_then(|row| self.related(row)) {
            if self.history.len() >= 12 {
                self.history.remove(0);
            }
            self.history.push(self.page.clone());
            self.dismiss();
            self.page.tab = tab;
            self.page.cursors[tab] = Cursor {
                pos,
                query: String::new(),
            };
        }
    }
    fn has_back(&self) -> bool {
        !self.history.is_empty()
    }
    fn back(&mut self) {
        if let Some(page) = self.history.pop() {
            self.dismiss();
            self.page = page
        }
    }
    pub(super) fn paste(&mut self, s: &str) {
        if self.search.is_none() || self.sheet != Sheet::None {
            return;
        }
        let cur = self.cursor_mut();
        let room = 100usize.saturating_sub(cur.query.chars().count());
        cur.query.extend(
            s.chars()
                .filter(|c| {
                    !c.is_control() && !matches!(*c,'\u{061c}'|'\u{200e}'..='\u{200f}'|'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{206f}')
                })
                .take(room),
        );
        cur.pos = 0;
        self.page.scroll = 0;
    }
    fn step(&mut self, up: bool) {
        let n = self.rows().len();
        if n != 0 {
            self.pick((self.cursor().pos + if up { n - 1 } else { 1 }) % n)
        }
    }
    pub(super) fn key(&mut self, key: KeyCode) {
        if key == F(2) {
            self.close = true;
            self.sheet = Sheet::None;
            return;
        }
        if key == F(6) && self.sheet == Sheet::None && !self.page.focus {
            self.collapsed = !self.collapsed;
            self.targets = Targets::default();
            return;
        }
        if key == F(4) {
            self.paused = !self.paused;
            return;
        }
        if key == F(1) {
            self.sheet = if self.sheet == Sheet::Keys {
                Sheet::None
            } else {
                Sheet::Keys
            };
            return;
        }
        if self.sheet == Sheet::Keys {
            match key {
                Esc | Char('?') | Enter => self.sheet = Sheet::None,
                F(8) | Char('.') => {
                    self.sheet = Sheet::None;
                    self.key(key);
                }
                _ => {}
            }
            return;
        }
        // Keep the old harness and chat shortcuts outside the filter editor.
        if self.search.is_none() || self.sheet == Sheet::Menu {
            let tab = match key {
                Char(c @ '1'..='4') => Some(c as usize - '1' as usize),
                Char('5') => Some(CONNECTIONS),
                Char('6') => Some(CHATS),
                _ => None,
            };
            if let Some(tab) = tab {
                self.switch(tab);
                return;
            }
        }
        if self.sheet == Sheet::Menu {
            let n = TABS.len();
            match key {
                Esc | Char('.') => self.sheet = Sheet::None,
                Down | Tab | Char('j') => self.menu_idx = (self.menu_idx + 1) % n,
                Up | BackTab | Char('k') => self.menu_idx = (self.menu_idx + n - 1) % n,
                Char('0') => self.projects = true,
                Enter => self.switch(self.menu_idx),
                _ => {}
            }
            return;
        }

        if self.search.is_some() {
            match key {
                Esc => {
                    *self.cursor_mut() = self.search.take().unwrap();
                    self.page.scroll = 0;
                }
                Enter => self.search = None,
                Up | Down => self.step(key == Up),
                Backspace => {
                    let cur = self.cursor_mut();
                    if let Some((idx, _)) = cur.query.grapheme_indices(true).next_back() {
                        cur.query.truncate(idx);
                        cur.pos = 0;
                    }
                }
                Delete => *self.cursor_mut() = Cursor::default(),
                Char(c) => self.paste(&c.to_string()),
                Tab | BackTab | F(8) => {
                    self.search = None;
                    self.key(key);
                }
                _ => {}
            }
            return;
        }
        let has_query = !self.cursor().query.is_empty();
        let has_record = self.current().is_some();
        let p = &mut self.page;
        match key {
            Char('0') => self.projects = true,
            Char('7') => self.switch(0),
            Char('?') => self.sheet = Sheet::Keys,
            Char('.') => {
                self.sheet = Sheet::Menu;
                self.menu_idx = p.tab;
            }
            F(8) => {
                p.review = false;
                p.focus = !p.focus;
                p.scroll = 0;
            }
            Tab | BackTab => self
                .switch((self.page.tab + if key == Tab { 1 } else { TABS.len() - 1 }) % TABS.len()),
            Char('/') => {
                p.review = false;
                p.scroll = 0;
                self.search = Some(self.cursor().clone());
            }
            Char('r' | 'R') => {
                self.refresh = !self.loading;
            }
            Esc | Char('q' | 'Q') if p.review => {
                p.review = false;
                p.scroll = 0;
            }
            Esc if has_query => {
                *self.cursor_mut() = Cursor::default();
                self.page.scroll = 0;
            }
            Esc if p.focus => {
                p.focus = false;
                p.scroll = 0;
            }
            Esc | Left if !self.history.is_empty() => self.back(),
            Esc | Char('q' | 'Q') => self.close = true,
            Enter if !has_record && has_query => self.key(Esc),
            Enter if !has_record => self.refresh = !self.loading,
            Char('l' | 'L') | Right => self.go_link(),
            Enter | Char(' ') if has_record && p.tab == CHATS => {
                self.chat = self
                    .current()
                    .and_then(|r| self.data.chats.get(&r.id))
                    .cloned();
            }
            Enter | Char(' ') if has_record && p.tab == 0 => {
                self.review = self.current().map(|r| r.id.clone());
            }
            Enter | Char(' ') if has_record => {
                self.page.review = !self.page.review;
                self.page.scroll = 0;
            }
            Char('>') | PageDown => {
                p.scroll =
                    (p.scroll + if key == PageDown { 5 } else { 1 }).min(self.targets.detail_limit)
            }
            Char('<') | PageUp => {
                p.scroll = p.scroll.saturating_sub(if key == PageUp { 5 } else { 1 })
            }
            Up | Char('k') if p.review => p.scroll = p.scroll.saturating_sub(1),
            Down | Char('j') if p.review => {
                p.scroll = (p.scroll + 1).min(self.targets.detail_limit)
            }
            Home if p.review => p.scroll = 0,
            End if p.review => p.scroll = self.targets.detail_limit,
            Home => self.pick(0),
            End => self.pick(self.rows().len().saturating_sub(1)),
            Up | Down | Char('j' | 'k') => self.step(matches!(key, Up | Char('k'))),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
