//! Native pages live inside the chat event loop. Saved documents and imported
//! replies are data, never instructions or prompts for a local model.
mod activity;
mod checklist;
mod checkout;
mod codiff;
mod collections;
pub(super) use collections::{CHATS, CONNECTIONS, FAMILIARS};
mod edits;
mod github;
mod library;
mod pages;
mod reader;
pub(super) use reader::copy_text;
pub(super) use reader::{Display as MediaDisplay, Protocol as GraphicsProtocol};
mod render;
mod runs;
mod sample;
mod selection;
mod session;
mod wrap;
use coven_workspace::{
    page::{Kind, Page, Row},
    reader::{
        github::{Explorer, Project},
        Reader,
    },
};
use crossterm::event::{Event, KeyCode as K, KeyEventKind, MouseButton, MouseEventKind};
use ratatui::layout::Rect;
use sample::CHECKS;
pub(super) use session::{same_session, text as safe_text, ReadSlot};
use std::sync::mpsc::{Receiver, TryRecvError};

#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    #[default]
    GitHub,
    Overview,
    Changes,
    Activity,
    Evidence,
    Page,
    Docs,
    Sessions,
    Help,
}
const TABS: [(Tab, &str); 9] = [
    (Tab::GitHub, "GitHub"),
    (Tab::Overview, "Overview"),
    (Tab::Changes, "Changes"),
    (Tab::Activity, "Activity"),
    (Tab::Evidence, "Evidence"),
    (Tab::Page, "Page"),
    (Tab::Docs, "Docs"),
    (Tab::Sessions, "Sessions"),
    (Tab::Help, "Help"),
];
impl Tab {
    fn index(self) -> usize {
        TABS.iter().position(|(tab, _)| *tab == self).unwrap()
    }
    fn name(self) -> &'static str {
        TABS[self.index()].1
    }
}
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Location {
    page: Option<uuid::Uuid>,
    sample: bool,
    tab: Tab,
    index: usize,
    filter: Option<bool>,
    os: Option<&'static str>,
}
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    id: uuid::Uuid,
    index: usize,
    scroll: u16,
    page: Page,
    checked: Vec<bool>,
    imported: bool,
    #[serde(default)]
    checklist: Option<checklist::Binding>,
    #[serde(default)]
    origin: Option<coven_workspace::Target>,
    source: Option<selection::Source>,
}
impl Document {
    fn new(page: Page) -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            index: 0,
            scroll: 0,
            checked: vec![false; page.rows.len()],
            imported: false,
            checklist: None,
            origin: None,
            source: None,
            page,
        }
    }
}
#[derive(Clone)]
struct State {
    pos: Location,
    tasks: Vec<usize>,
    checked: [bool; 8],
    chart: bool,
    generated: Option<Document>,
}
impl Default for State {
    fn default() -> Self {
        Self {
            pos: Location::default(),
            tasks: vec![0, 1],
            checked: [false; 8],
            chart: true,
            generated: None,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Rename,
    Forget,
    Decision,
    Ask,
    Address,
    Project,
    Branch,
    Filter,
    Line,
    Find,
}
impl Mode {
    fn label(self) -> &'static str {
        match self {
            Self::Rename => "New title",
            Self::Forget => "Type forget",
            Self::Decision => "Proposal ID",
            Self::Ask => "Filter",
            Self::Address => "Open",
            Self::Project => "GitHub",
            Self::Branch => "Branch",
            Self::Filter => "Files",
            Self::Line => "Line",
            Self::Find => "Find",
        }
    }
}
#[derive(Clone, Copy)]
enum Hit {
    Key(K),
    SourceLine(usize),
    Row(usize),
    Entry(usize),
    Page(usize),
    Saved(usize),
}
#[derive(Default)]
pub(super) struct Browser {
    pub(super) ambient: super::ambient::Ambient,
    pub(super) open: bool,
    pub(super) refresh: bool,
    pub(super) import: bool,
    state: State,
    back: Vec<Location>,
    forward: Vec<Location>,
    shelf: pages::Shelf,
    undo: Vec<State>,
    marks: Vec<Location>,
    mode: Option<Mode>,
    input: String,
    notice: String,
    pub(super) draft: Option<(crate::store::SessionRecord, String)>,
    reader: Reader,
    github: Explorer,
    repo_reader: Option<Box<reader::Reader>>,
    project_view: github::View,
    suggestion: usize,
    panel: session::Panel,
    activity: Option<activity::Activity>,
    checkout: checkout::View,
    collections: collections::Collections,
    pub(super) read_chat: Option<(crate::store::SessionRecord, usize)>,
    review: Option<selection::Source>,
    windows: Vec<(Rect, ratatui::style::Color)>,
    hits: Vec<(Rect, Hit)>,
    scroll: u16,
    palette: Option<usize>,
    detail_area: Option<Rect>,
    patch_map: super::selection::TextMap,
    patch_split: Option<bool>,
    component_layout: std::collections::VecDeque<render::ComponentLayout>,
    focus_detail: bool,
    hunk: usize,
    doc_top: usize,
    document_layout: render::DocumentLayout,
}
fn remember<T>(stack: &mut Vec<T>, entry: T) {
    if stack.len() >= 24 {
        stack.remove(0);
    }
    stack.push(entry)
}
impl Browser {
    pub(super) fn take_copy_map(&mut self, map: &mut super::selection::TextMap) {
        if self.in_collections() {
            self.collections.take_copy_map(map);
            map.managed = true;
        } else if self.patch_map.managed {
            std::mem::swap(map, &mut self.patch_map);
        } else if self.reading_repo() {
            if let Some(reader) = &mut self.repo_reader {
                std::mem::swap(map, &mut reader.copy_map);
                map.managed = true;
            }
        }
    }
    pub(super) fn browse_projects(&mut self) {
        self.open = true;
        self.notice.clear();
        if self.tab() != Tab::GitHub {
            self.go(Tab::GitHub);
        }
    }

    pub(super) fn message(&mut self, s: &str) {
        self.notice = s.into();
    }
    fn tab(&self) -> Tab {
        self.state.pos.tab
    }
    fn ids(&self) -> Vec<usize> {
        let loc = self.state.pos;
        if self.live_tab() {
            return (0..self.session_rows().len()).collect();
        }
        match loc.tab {
            Tab::Evidence => (0..CHECKS.len()).collect(),
            Tab::Activity => self.state.tasks.clone(),
            Tab::Page => (0..self
                .state
                .generated
                .as_ref()
                .map_or(0, |d| d.page.rows.len()))
                .collect(),
            Tab::Overview | Tab::Changes => CHECKS
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    loc.filter.is_none_or(|ok| ok == c.passed) && loc.os.is_none_or(|os| os == c.os)
                })
                .map(|(id, _)| id)
                .collect(),
            _ => vec![],
        }
    }
    fn clamp(&mut self) {
        let rows = self.ids();
        if !rows.contains(&self.state.pos.index) {
            self.state.pos.index = rows.first().copied().unwrap_or(0);
        }
    }
    fn visit(&mut self, pos: Location) {
        self.shelf.cursor = None;
        if self.state.pos.tab == Tab::Page && pos.tab != Tab::Page {
            self.flush_pages();
        }
        self.focus_detail = false;
        self.hunk = 0;
        self.scroll = 0;
        if self.state.pos != pos {
            remember(&mut self.back, self.state.pos);
            self.forward.clear();
            self.state.pos = pos;
        }
        self.clamp();
        self.refresh = self.tab() == Tab::Sessions;
    }
    fn go(&mut self, tab: Tab) {
        let mut pos = self.state.pos;
        if !matches!(
            tab,
            Tab::Overview | Tab::Changes | Tab::Activity | Tab::Evidence
        ) {
            pos.sample = false;
        }
        if tab != pos.tab && !pos.sample {
            pos.index = 0;
        }
        if tab != pos.tab
            && (matches!(
                tab,
                Tab::Page | Tab::Sessions | Tab::Docs | Tab::GitHub | Tab::Help
            ) || matches!(
                pos.tab,
                Tab::Page | Tab::Sessions | Tab::Docs | Tab::GitHub | Tab::Help
            ))
        {
            pos.index = 0;
        }
        if tab == Tab::Sessions && pos.tab != Tab::Sessions {
            self.collections.switch(0);
        }
        pos.tab = tab;
        pos.page = None;
        if tab == Tab::Page {
            if let Some(doc) = &self.state.generated {
                pos.page = Some(doc.id);
                pos.index = doc.index;
                let scroll = doc.scroll;
                self.visit(pos);
                self.scroll = scroll;
                return;
            }
        }
        self.visit(pos);
        if tab == Tab::Page && !self.shelf.docs.is_empty() {
            self.shelf.cursor = Some(0);
        }
    }
    fn history(&mut self, forward: bool) {
        self.stash();
        let (from, to) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        if let Some(next) = from.pop() {
            remember(to, self.state.pos);
            self.focus_detail = false;
            self.hunk = 0;
            self.scroll = 0;
            if let Some(id) = next.page {
                self.state.generated = self.shelf.docs.iter().find(|d| d.id == id).cloned();
                if let Some(d) = &self.state.generated {
                    self.scroll = d.scroll;
                }
            }
            self.state.pos = next;
            self.clamp();
            self.refresh = self.tab() == Tab::Sessions;
        }
    }
    fn checkpoint(&mut self) {
        remember(&mut self.undo, self.state.clone())
    }
    fn undo(&mut self) {
        if let Some(old) = self.undo.pop() {
            self.stash();
            self.state = old;
            self.scroll = self.state.generated.as_ref().map_or(0, |d| d.scroll);
            self.focus_detail = false;
            self.hunk = 0;
            self.clamp();
            self.refresh = self.tab() == Tab::Sessions;
            self.notice = "Undone".into();
        } else {
            self.notice = "Nothing to undo".into()
        }
    }
    fn step(&mut self, d: isize) {
        if self.tab() == Tab::GitHub {
            self.project_step(d);
            return;
        }
        if self.tab() == Tab::Docs {
            self.reader.step(d);
            return;
        }
        let ids = self.ids();
        if let Some(i) = ids.iter().position(|&i| i == self.state.pos.index) {
            self.state.pos.index = ids[i.saturating_add_signed(d).min(ids.len() - 1)];
        }
    }
    pub(super) fn window_frames(&self) -> &[(Rect, ratatui::style::Color)] {
        if self.in_collections() {
            self.collections.frames()
        } else {
            &self.windows
        }
    }
    fn in_collections(&self) -> bool {
        self.tab() == Tab::Sessions
            && self.mode.is_none()
            && self.palette.is_none()
            && self.review.is_none()
            && self.checkout.source.is_none()
    }

    pub(super) fn open_collections(&mut self, tab: usize) {
        // Keep pending prompts and source inspection intact.
        if self.mode.is_some()
            || self.review.is_some()
            || self.checkout.source.is_some()
            || self.checkout.pending.is_some()
        {
            return;
        }
        self.palette = None;
        self.pause_media();
        self.open = true;
        self.go(Tab::Sessions);
        self.collections.switch(tab);
        self.refresh_sessions();
    }

    fn collection_key(&mut self, key: K) {
        self.collections.key(key);
        let close = std::mem::take(&mut self.collections.close);
        let projects = std::mem::take(&mut self.collections.projects);
        if close || projects {
            self.panel.cancel();
            self.refresh = false;
            self.save_positions();
            self.open = !close;
            self.go(Tab::GitHub);
        } else if std::mem::take(&mut self.collections.refresh) {
            self.refresh = true;
        } else if let Some(chat) = self.collections.chat.take() {
            self.read_chat = Some(chat);
        } else if let Some(id) = self.collections.review.take() {
            self.open_session(Some(&id), None);
        }
    }

    fn load_sessions(&mut self, list: Option<collections::Snapshot>) {
        self.notice = list
            .as_ref()
            .and_then(|s| s.errors[0])
            .unwrap_or(if list.is_none() {
                "Records unavailable"
            } else {
                ""
            })
            .into();
        self.collections.install(list);
    }
    pub(super) fn import_reply(&mut self, reply: Option<&str>) {
        self.import = false;
        let Some(reply) = reply else {
            self.notice = "Wait for a chat reply with a Markdown list".into();
            return;
        };
        match coven_workspace::page::from_reply(reply) {
            Ok(page) => {
                let mut doc = Document::new(page);
                doc.imported = true;
                self.accept(doc, false, "Chat snapshot · unverified · P save");
            }
            Err(e) => self.notice = e.into(),
        }
    }
    pub(super) fn busy(&self) -> bool {
        self.checkout.pending.is_some()
            || self.panel.busy()
            || self.project_view.search.is_some()
            || self.github.reader().busy()
            || self.reader.busy()
    }
    // Async reader downloads need ticks, but must not block chat, session
    // review or the workspace menu while the user is on another page.
    pub(super) fn needs_poll(&self) -> bool {
        self.busy()
            || self
                .repo_reader
                .as_ref()
                .is_some_and(|r| r.busy() || (self.open && self.reading_repo() && r.playing()))
    }
    pub(super) fn paint_media(
        &mut self,
        display: &mut MediaDisplay,
        out: &mut impl std::io::Write,
        resized: bool,
    ) -> std::io::Result<()> {
        let packet = if self.open && self.reading_repo() {
            self.repo_reader.as_mut().and_then(|r| r.packet.take())
        } else {
            None
        };
        display.paint(out, packet, resized)
    }
    pub(super) fn pause_media(&mut self) {
        if let Some(reader) = self.repo_reader.as_mut() {
            reader.pause();
        }
    }
    pub(super) fn poll(&mut self) -> bool {
        if self.repo_reader.as_mut().is_some_and(|r| r.poll()) {
            return true;
        }
        if self.poll_search() || self.poll_checkout() || self.poll_panel() {
            return true;
        }
        if let Some(result) = self.github.poll() {
            self.arrived(result);
            return true;
        }
        if let Some(result) = self.reader.poll() {
            self.doc_top = 0;
            self.notice = result.err().unwrap_or_default().into();
            return true;
        }
        false
    }
    pub(super) fn cancel(&mut self) -> bool {
        if self.reading_repo() {
            self.close_reader();
            return true;
        }
        if self.in_collections() {
            self.collection_key(K::Esc);
            return true;
        }
        if self.checkout.source.take().is_some() || self.checkout.pending.take().is_some() {
            self.notice.clear();
            return true;
        }
        if self.palette.take().is_some()
            || self.review.take().is_some()
            || self.mode.take().is_some()
            || self.panel.cancel()
            || self.project_view.search.take().is_some()
            || self.github.cancel()
            || self.reader.cancel()
        {
            self.input.clear();
            self.project_view.restore = None;
            self.scroll = 0;
            self.notice = "Cancelled".into();
            true
        } else {
            false
        }
    }
    fn start(&mut self, mode: Mode) {
        self.mode = Some(mode);
        self.input.clear();
        self.notice = match mode {
            Mode::Rename => "Enter a title · 72 characters max",
            Mode::Forget => "Remove this page and saved copy · type forget · Esc cancel",
            Mode::Decision => "Read an independent Ward proposal for this familiar",
            Mode::Ask => "Try: show blockers, compare platforms, make a checklist",
            Mode::Address => "Organization/Repo, coven://overview or approved HTTPS docs",
            Mode::Project => "Name, owner/repo or GitHub URL",
            Mode::Branch => "Enter a branch name · blank returns to the default branch",
            Mode::Filter => "Filter filenames · Enter keeps matches · Esc cancels",
            Mode::Line => "Go to source line",
            Mode::Find => "Search the current document",
        }
        .into()
    }
    fn submit(&mut self, mode: Mode, line: &str) {
        match mode {
            Mode::Rename => self.rename_page(line),
            Mode::Forget => self.forget_page(line),
            Mode::Project => self.search_or_open(line),
            Mode::Filter => self.filter_files(line),
            Mode::Line => {
                self.notice = self
                    .github
                    .go_line(line.parse().unwrap_or(0))
                    .err()
                    .unwrap_or("Line selected")
                    .into()
            }
            Mode::Branch => {
                self.record_position();
                let result = if line.is_empty() {
                    self.github
                        .root()
                        .ok_or("Open a project first")
                        .and_then(str::parse)
                        .and_then(|p| self.github.open(p))
                } else {
                    self.github.switch_branch(line)
                };
                self.notice = result.err().unwrap_or_default().into();
            }
            Mode::Address if line.parse::<Project>().is_ok() => self.project_input(line),
            Mode::Address => {
                if let Some(tab) = TABS
                    .iter()
                    .find(|(_, n)| n.eq_ignore_ascii_case(line.trim_start_matches("coven://")))
                {
                    self.go(tab.0)
                } else {
                    self.open_url(line)
                }
            }
            Mode::Find if self.tab() == Tab::GitHub => {
                self.notice = self.github.find(line).err().unwrap_or("Match").into()
            }
            Mode::Find => self.notice = self.reader.find(line).err().unwrap_or("Match").into(),
            Mode::Decision => self.choose_decision(line),
            Mode::Ask => self.command(line),
        }
    }
    fn open_url(&mut self, url: &str) {
        match self.reader.open(url) {
            Ok(()) => self.go(Tab::Docs),
            Err(e) => self.notice = e.into(),
        }
    }
    fn command(&mut self, line: &str) {
        let q = line.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|w| q.contains(w));
        if has(&["checklist", "tasks"]) {
            let tasks: Vec<_> = CHECKS
                .iter()
                .enumerate()
                .filter(|(_, c)| !c.passed && self.state.pos.os.is_none_or(|os| os == c.os))
                .map(|(i, _)| i)
                .collect();
            if tasks.is_empty() {
                self.notice = "No blockers here · A clears filters".into();
                return;
            }
            self.checkpoint();
            self.state.tasks = tasks;
            self.go(Tab::Activity);
        } else if has(&["chart", "trend"]) {
            self.checkpoint();
            self.state.chart = !has(&["hide", "remove"]);
            self.go(Tab::Overview)
        } else if has(&["source", "log"]) {
            self.go(Tab::Evidence)
        } else if has(&["session"]) {
            self.go(Tab::Sessions)
        } else if has(&["undo"]) {
            self.undo()
        } else {
            let os = ["Windows", "Linux", "macOS"]
                .into_iter()
                .find(|os| q.contains(&os.to_lowercase()));
            let filter = if has(&["fail", "block", "broken"]) {
                Some(false)
            } else if has(&["pass", "green"]) {
                Some(true)
            } else {
                None
            };
            let tab = if has(&["compare", "platforms"]) {
                Tab::Changes
            } else {
                Tab::Overview
            };
            if tab == Tab::Overview
                && os.is_none()
                && filter.is_none()
                && !has(&["all", "reset", "release"])
            {
                self.notice = "Unknown filter".into();
                return;
            }
            self.checkpoint();
            self.visit(Location {
                tab,
                sample: true,
                page: None,
                filter,
                os,
                index: 0,
            })
        }
    }
    fn activate(&mut self) {
        let i = self.state.pos.index;
        if self.live_tab() {
            self.open_record();
            return;
        }
        if self.tab() == Tab::GitHub {
            self.project_activate();
            return;
        }
        if self.tab() == Tab::Docs {
            if self.reader.items().is_empty() {
                self.open_url("https://ratatui.rs/")
            } else {
                self.notice = self.reader.follow().err().unwrap_or("").into()
            }
            return;
        }
        if self.tab() == Tab::Page && self.state.generated.is_none() {
            self.page_key(K::Char('l'));
            return;
        }
        if self.ids().is_empty() {
            return;
        }
        match self.tab() {
            Tab::Activity => {
                self.checkpoint();
                self.state.checked[i] = !self.state.checked[i];
            }
            Tab::Page => {
                let Some(r) = self
                    .state
                    .generated
                    .as_ref()
                    .and_then(|d| d.page.rows.get(i))
                else {
                    return;
                };
                match r.kind {
                    Kind::Task | Kind::Group => {
                        self.checkpoint();
                        if let Some(d) = &mut self.state.generated {
                            d.checked[i] = !d.checked[i]
                        }
                    }
                    Kind::Link => {
                        if let Some(index) = self
                            .state
                            .generated
                            .as_ref()
                            .and_then(|d| d.page.rows.iter().position(|t| t.id == r.detail))
                        {
                            self.visit(Location {
                                index,
                                ..self.state.pos
                            });
                        }
                    }
                    _ => self.focus_detail = !self.focus_detail,
                }
            }
            Tab::Evidence => {
                self.checkpoint();
                if !self.state.tasks.contains(&i) {
                    self.state.tasks.push(i)
                }
                self.go(Tab::Activity)
            }
            _ => self.go(Tab::Evidence),
        }
    }
    fn edit_input(&mut self, s: &str) {
        let room = 400usize.saturating_sub(self.input.chars().count());
        self.input.extend(
            s.chars()
                .filter(|c| {
                    !c.is_control() && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                })
                .take(room),
        );
    }
    pub(super) fn event(&mut self, event: Event) {
        if self.reading_repo() {
            self.reader_event(event);
            return;
        }
        self.capture_cursor();
        // While replay is paging, a manual navigation takes priority over
        // a pending checklist jump. A resize should not cancel it.
        if !self.busy() && matches!(event, Event::Key(_) | Event::Mouse(_)) {
            self.panel.jump = None;
        }
        if self.in_collections() {
            match event {
                Event::Key(k) if k.kind == KeyEventKind::Press => self.collection_key(k.code),
                Event::Paste(text) => self.collections.paste(&text),
                Event::Mouse(mouse) => {
                    if let Some(k) = self.collections.mouse(mouse) {
                        self.collection_key(k)
                    }
                }
                _ => {}
            }
            return;
        }
        let key = match event {
            Event::Key(k) if k.kind == KeyEventKind::Press => k.code,
            Event::Paste(text) if self.mode.is_some() => {
                self.edit_input(&text);
                return;
            }
            Event::Paste(text)
                if self.tab() == Tab::GitHub
                    && self.github.url().is_none()
                    && self.palette.is_none()
                    && self.project_view.library_index.is_none()
                    && !self.busy() =>
            {
                self.start(Mode::Project);
                self.edit_input(&text);
                return;
            }
            Event::Mouse(mouse) if self.mode.is_none() => match mouse.kind {
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
                    if self
                        .detail_area
                        .is_some_and(|area| area.contains((mouse.column, mouse.row).into())) =>
                {
                    K::Char(if mouse.kind == MouseEventKind::ScrollUp {
                        '<'
                    } else {
                        '>'
                    })
                }
                MouseEventKind::ScrollUp => K::Up,
                MouseEventKind::ScrollDown => K::Down,
                MouseEventKind::Down(MouseButton::Left) => {
                    let Some((_, key)) = self
                        .hits
                        .iter()
                        .find(|(r, _)| r.contains((mouse.column, mouse.row).into()))
                    else {
                        return;
                    };
                    match *key {
                        Hit::Key(k) => k,
                        Hit::SourceLine(i) => {
                            if let Some(view) = &mut self.checkout.source {
                                view.cursor = i;
                            }
                            return;
                        }
                        Hit::Entry(i) => {
                            if !self.busy() {
                                self.open_entry(i);
                            }
                            return;
                        }
                        Hit::Page(i) => {
                            self.open_index(i);
                            return;
                        }
                        Hit::Saved(i) => {
                            if !self.busy() {
                                self.open_saved(i);
                            }
                            return;
                        }
                        Hit::Row(i) => {
                            if !self.busy() {
                                self.scroll = 0;
                                self.hunk = 0;
                                if self.tab() == Tab::GitHub {
                                    if self.github.current().is_none() {
                                        self.suggestion = i;
                                        self.activate();
                                    } else {
                                        self.project_view.tree = None;
                                        self.github.select(i);
                                    }
                                } else if self.tab() == Tab::Docs {
                                    let here = self.reader.index();
                                    if i == here
                                        && self
                                            .reader
                                            .items()
                                            .get(i)
                                            .is_some_and(|item| item.link.is_some())
                                    {
                                        self.activate();
                                    } else {
                                        self.reader.step(i as isize - here as isize);
                                    }
                                } else if self.state.pos.index == i {
                                    self.activate()
                                } else {
                                    self.state.pos.index = i
                                }
                            }
                            return;
                        }
                    }
                }
                _ => return,
            },
            _ => return,
        };
        self.key(key);
    }
    fn key(&mut self, key: K) {
        if self.in_collections() {
            self.collection_key(key);
            return;
        }
        // Caps Lock or Shift should not change the shortcut layer.
        let key = match key {
            K::Char(c) if self.mode.is_none() => K::Char(c.to_ascii_lowercase()),
            other => other,
        };
        if key == K::Char('f') && self.checkout.source.is_some() && self.live_tab() {
            self.live_key(key);
            return;
        }
        if let Some(view) = &mut self.checkout.source {
            if matches!(key, K::Char('s' | 'q') | K::Esc | K::Backspace | K::Enter) {
                self.checkout.source = None;
            } else {
                view.key(key);
            }
            return;
        }
        if key == K::F(2) && self.tab() == Tab::GitHub && self.busy() {
            self.save_positions();
            self.open = false;
            return;
        }
        if key == K::Esc && self.cancel() {
            return;
        }
        if self.busy() {
            return;
        }
        if self.review.is_some() {
            self.review_key(key);
            return;
        }
        if let Some(mode) = self.mode {
            match key {
                K::Char(c) => self.edit_input(&c.to_string()),
                K::Backspace => {
                    self.input.pop();
                }
                K::Enter => {
                    self.mode = None;
                    self.notice.clear();
                    let line = std::mem::take(&mut self.input);
                    if !line.trim().is_empty() || matches!(mode, Mode::Branch | Mode::Filter) {
                        self.submit(mode, line.trim())
                    }
                }
                _ => {}
            }
            return;
        }
        if self.palette.is_some() {
            self.palette_key(key);
            return;
        }
        if key == K::Char('.') {
            self.shelf.cursor = None;
            self.project_view.library_index = None;
            self.palette = Some(0);
            return;
        }
        if self.page_key(key) || self.checklist_key(key) {
            return;
        }
        if self.tab() == Tab::Page && key == K::Char('s') {
            if let Some(target) = self.state.generated.as_ref().and_then(|d| d.origin.clone()) {
                self.open_session(None, Some(target));
                return;
            }
        }
        if self.tab() == Tab::Page && self.source().is_some() {
            match key {
                K::Char('s') => {
                    self.return_to_source();
                    return;
                }
                K::Char('x') => {
                    self.review = self.source().cloned();
                    self.scroll = 0;
                    self.notice.clear();
                    return;
                }
                _ => {}
            }
        }
        self.notice.clear();
        if self.tab() == Tab::GitHub && self.project_view.library_index.is_some() {
            self.library_key(key);
            return;
        }
        if self.focus_detail && matches!(key, K::Esc | K::Backspace) {
            self.focus_detail = false;
            self.scroll = 0;
            return;
        }
        if self.focus_detail
            && matches!(
                key,
                K::Up | K::Down | K::PageUp | K::PageDown | K::Home | K::End
            )
        {
            self.scroll = match key {
                K::Up => self.scroll.saturating_sub(1),
                K::Down => self.scroll.saturating_add(1),
                K::PageUp => self.scroll.saturating_sub(6),
                K::PageDown => self.scroll.saturating_add(6),
                K::End => u16::MAX,
                _ => 0,
            };
            return;
        }
        if key == K::Char('v')
            && self.tab() == Tab::Changes
            && self.live_tab()
            && self
                .session_rows()
                .get(self.state.pos.index)
                .is_some_and(|row| row.kind == Kind::Diff)
        {
            if let Some(body) = self.detail_area {
                if body.width >= codiff::MIN_SPLIT {
                    let split = !codiff::split(body.width, self.patch_split);
                    self.patch_split = (split != codiff::split(body.width, None)).then_some(split);
                }
            }
            return;
        }
        if self.hunk_key(key) {
            return;
        }
        if key == K::Char('9') {
            self.visit(Location {
                tab: Tab::Overview,
                sample: !self.state.pos.sample,
                ..Location::default()
            });
            return;
        }
        if key == K::Char('>') {
            self.scroll = self.scroll.saturating_add(2);
            return;
        }
        if key == K::Char('<') {
            self.scroll = self.scroll.saturating_sub(2);
            return;
        }
        if !matches!(
            key,
            K::Char('e' | 'g' | 'i' | '+' | 'q' | 's' | 'f') | K::Esc | K::F(2)
        ) {
            self.scroll = 0;
            self.hunk = 0;
        }
        if key == K::Esc
            && self.live_tab()
            && self.back.last().is_some_and(|p| p.tab == Tab::Sessions)
        {
            self.history(false);
            return;
        }
        if self.live_tab() {
            match key {
                K::F(4) => return self.collections.key(key),
                K::F(8) if !self.session_rows().is_empty() => {
                    self.focus_detail = !self.focus_detail;
                    self.scroll = 0;
                    return;
                }
                K::Tab if self.tab() == Tab::Evidence => return self.go(Tab::Overview),
                K::BackTab if self.tab() == Tab::Overview => return self.go(Tab::Evidence),
                _ => {}
            }
        }
        if self.live_tab() && self.live_key(key) {
            return;
        }
        if self.tab() == Tab::GitHub && self.project_key(key) {
            return;
        }
        match key {
            K::Esc | K::F(2) | K::Char('q') => {
                self.save_positions();
                self.open = false;
            }
            K::Char(c @ '0'..='8') => self.go(TABS[c as usize - '0' as usize].0),
            K::Char('?') => self.go(Tab::Help),
            K::Tab => self.go(TABS[(self.tab().index() + 1) % TABS.len()].0),
            K::BackTab => self.go(TABS[(self.tab().index() + TABS.len() - 1) % TABS.len()].0),
            K::Left => self.history(false),
            K::Right => self.history(true),
            K::Up | K::Char('k') => self.step(-1),
            K::Down | K::Char('j') => self.step(1),
            K::PageUp => self.step(-6),
            K::PageDown => self.step(6),
            K::Enter | K::Char(' ') => self.activate(),
            K::Char('/') if self.state.pos.sample => self.start(Mode::Ask),
            K::Char('o') => self.start(Mode::Address),
            K::Char('i') => self.import = true,
            K::Char('e')
                if self.tab() == Tab::Page
                    && self.state.generated.as_ref().is_some_and(|d| d.imported) =>
            {
                self.notice = "Revise in chat, then press I to import again".into()
            }
            K::Char('u') => self.undo(),
            K::Char('d') if self.tab() == Tab::Docs => {
                self.open_url("https://docs.opencoven.ai/docs")
            }
            K::Home if self.tab() == Tab::Docs => self.reader.step(-350),
            K::End if self.tab() == Tab::Docs => self.reader.step(350),
            K::Char(c @ ('l' | 'n')) if self.tab() == Tab::Docs => {
                let items = self.reader.items();
                let here = self.reader.index();
                if let Some(id) = (1..=items.len())
                    .map(|offset| (here + offset) % items.len())
                    .find(|&i| {
                        if c == 'l' {
                            items[i].link.is_some()
                        } else {
                            matches!(
                                items[i].kind,
                                coven_workspace::reader::BlockKind::Heading(_)
                            )
                        }
                    })
                {
                    self.reader.step(id as isize - here as isize);
                } else {
                    self.notice = if c == 'l' {
                        "No eligible links"
                    } else {
                        "No headings"
                    }
                    .into();
                }
            }
            K::Char('f') if self.tab() == Tab::Docs => self.start(Mode::Find),
            K::Char('p') if self.tab() == Tab::Docs => {
                self.notice = self
                    .reader
                    .pin()
                    .err()
                    .unwrap_or("Pinned · B to browse")
                    .into()
            }
            K::Char('b') if self.tab() == Tab::Docs => {
                self.notice = self
                    .reader
                    .browse()
                    .err()
                    .unwrap_or("↑↓ pins · B return")
                    .into()
            }
            K::Char('[') if self.tab() == Tab::Docs => self.reader.history(-1),
            K::Char(']') if self.tab() == Tab::Docs => self.reader.history(1),
            K::Char('p') => {
                remember(&mut self.marks, self.state.pos);
                self.notice = "Bookmarked · B cycles bookmarks".into()
            }
            K::Char('b') => {
                if let Some(&pos) = self.marks.last() {
                    self.visit(pos);
                    self.marks.rotate_right(1)
                } else {
                    self.notice = "P bookmarks a view".into()
                }
            }
            _ if !self.state.pos.sample => {}
            K::Char('a') => self.command("all"),
            K::Char('f') => self.command("show blockers"),
            K::Char('c') => self.command("compare platforms"),
            K::Char('t') => self.command("make a checklist"),
            K::Char('h') => self.command(if self.state.chart {
                "hide chart"
            } else {
                "show chart"
            }),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
