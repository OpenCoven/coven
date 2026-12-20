//! In-process adaptation of the supplied Coven Reader. The host owns terminal
//! lifecycle, input, theme, project selection and the return path to chat.
mod clipboard;
pub(in crate::tui::chat) use clipboard::send as copy_text;
mod diff;
mod folds;
mod graphics;
mod media;
pub(in crate::tui::chat) use graphics::{Display, Protocol};
mod ui;
use super::{Event, KeyEventKind, MouseButton, MouseEventKind, Project, Rect, K};
use coven_workspace::reader::github::review::{self, Data, File, Item, Job, R};
use ratatui::Frame;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
    thread,
};

#[derive(Copy, Clone)]
enum Target {
    Key(K),
    Entry(usize),
    Viewed(usize),
    Media(usize),
    Line(usize),
    Fold(usize),
    Choice(usize),
    ClearFilter,
    Copy(usize),
    Body,
}

impl Drop for Reader {
    fn drop(&mut self) {
        for flag in &self.cancelled {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

impl Reader {
    pub(super) fn start(project: Project) -> Self {
        let mut reader = Self::new(project);
        reader.refresh();
        reader
    }

    pub(super) fn busy(&self) -> bool {
        self.copying.is_some()
            || self.syntax.busy()
            || self.busy.contains(&true)
            || self.player.as_ref().is_some_and(media::Player::loading)
    }
    pub(super) fn playing(&self) -> bool {
        self.tab == 0
            && self.read
            && !self.help
            && self.prompt.is_none()
            && self.player.as_ref().is_some_and(|p| p.playing)
    }
    pub(super) fn pause(&mut self) {
        if let Some(p) = &mut self.player {
            p.playing = false;
        }
    }

    pub(super) fn render(&mut self, f: &mut Frame) {
        self.packet = None;
        self.targets.clear();
        self.focused.clear();
        if self.prompt.as_ref().is_none_or(|p| p.kind != 'c') {
            self.copies.clear();
        }
        self.copy_map.clear();
        ui::draw(f, self);
        if self.help || self.prompt.is_some() {
            self.copy_map.clear();
        }
    }

    fn target(&self, x: u16, y: u16) -> Option<Target> {
        self.targets
            .iter()
            .rev()
            .find(|(r, _)| r.contains((x, y).into()))
            .map(|(_, t)| *t)
    }

    pub(super) fn location(&self) -> super::library::Location {
        if let Some(doc) = self.docs.get(&self.file) {
            let url = format!(
                "{}/blob/{}/{}",
                self.project.url(),
                self.rev,
                encode(&self.file)
            );
            super::library::Location::new(&url, doc.pos)
        } else {
            super::library::Location::new(self.project.url(), 0)
        }
    }

    pub(super) fn event(&mut self, event: Event) -> Action {
        let key = match event {
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                if k.code == K::Char('c') && !k.modifiers.is_empty() {
                    return Action::Stay;
                }
                k.code
            }
            Event::Paste(text) if self.prompt.is_some() => {
                let clean: String = text
                    .chars()
                    .filter(|c| {
                        !c.is_control()
                            && !matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                    })
                    .take(400)
                    .collect();
                let prompt = self.prompt.as_mut().unwrap();
                prompt.q.extend(
                    clean
                        .chars()
                        .take(400usize.saturating_sub(prompt.q.chars().count())),
                );
                prompt.pos = 0;
                self.prompt_key(K::Up);
                return Action::Stay;
            }
            Event::Mouse(m) => {
                let hit = self.target(m.column, m.row);
                match m.kind {
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        if self.prompt.is_none() {
                            match hit {
                                Some(Target::Entry(_) | Target::Viewed(_)) => self.read = false,
                                Some(
                                    Target::Media(_)
                                    | Target::Line(_)
                                    | Target::Fold(_)
                                    | Target::Body,
                                ) => self.read = true,
                                _ => {}
                            }
                        }
                        if m.kind == MouseEventKind::ScrollUp {
                            K::Up
                        } else {
                            K::Down
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => match hit {
                        Some(Target::Key(k)) => k,
                        Some(Target::ClearFilter) => {
                            self.clear_filter();
                            return Action::Stay;
                        }
                        Some(Target::Copy(index)) => {
                            self.copy(index);
                            return Action::Stay;
                        }
                        Some(Target::Choice(pos)) => {
                            if let Some(p) = self.prompt.as_mut() {
                                p.pos = pos;
                            }
                            K::Enter
                        }
                        Some(Target::Viewed(index)) => {
                            self.toggle_viewed(index);
                            return Action::Stay;
                        }
                        Some(Target::Entry(pos)) => {
                            self.read = false;
                            self.pane[self.tab].pos = pos;
                            self.pane[self.tab].scroll = 0;
                            if self.tab == 4 {
                                self.reparse();
                            }
                            K::Enter
                        }
                        Some(Target::Fold(pos)) => {
                            if let Some(doc) = self.docs.get_mut(&self.file) {
                                doc.toggle_fold(pos);
                                self.read = true;
                            }
                            return Action::Stay;
                        }
                        Some(Target::Media(idx)) => {
                            // Keep the exact scroll and wrapped row of the originating document.
                            self.open_reference(idx);
                            return Action::Stay;
                        }
                        Some(Target::Line(pos)) => {
                            if let Some(d) = self.docs.get_mut(&self.file) {
                                if d.pos != pos {
                                    d.part = 0;
                                }
                                d.pos = pos;
                            }
                            self.read = true;
                            return Action::Stay;
                        }
                        Some(Target::Body) => {
                            self.read = true;
                            if let Some(player) = self.player.as_ref().filter(|_| self.tab == 0) {
                                if !player.graphics.view.full {
                                    K::Char('f')
                                } else if player.animated() {
                                    K::Char(' ')
                                } else if player.frame().is_some() {
                                    K::Char(if player.graphics.view.zoomed() {
                                        '0'
                                    } else {
                                        '+'
                                    })
                                } else {
                                    return Action::Stay;
                                }
                            } else {
                                return Action::Stay;
                            }
                        }
                        None => return Action::Stay,
                    },
                    _ => return Action::Stay,
                }
            }
            _ => return Action::Stay,
        };
        if key != K::Char(' ') {
            self.pause();
        }
        if key == K::F(2) {
            return Action::Chat;
        }
        if !self.help && self.prompt.is_none() {
            match key {
                K::Char('v' | 'V') => return Action::Html,
                K::Char('P') if self.tab == 0 && self.docs.contains_key(&self.file) => {
                    return Action::Bookmark
                }
                K::Char('.') => return Action::Menu,
                K::Backspace => return Action::Projects,
                _ => {}
            }
        }
        if self.key(key) {
            Action::Projects
        } else {
            Action::Stay
        }
    }
}

pub(super) enum Action {
    Stay,
    Chat,
    Projects,
    Html,
    Bookmark,
    Menu,
}

#[derive(Default)]
struct Doc {
    lines: Vec<String>,
    pos: usize,
    x: usize,
    markdown: bool,
    folds: Option<folds::Folds>,
    index: std::sync::OnceLock<ui::Index>,
    // Display offset within a wrapped source line. Links remain source-based.
    part: usize,
    heights: HashMap<usize, usize>,
    wrap_width: u16,
}
#[derive(Default)]
struct Pane {
    pos: usize,
    scroll: usize,
    x: usize,
    filter: String,
}
struct Prompt {
    kind: char,
    q: String,
    pos: usize,
}
struct Entry {
    name: String,
    dir: bool,
    depth: usize,
}
type Reply = (usize, u64, R<Data>);
pub(super) struct Reader {
    pub(super) project: Project,
    pub(super) packet: Option<graphics::Packet>,
    targets: Vec<(Rect, Target)>,
    pub(super) copy_map: crate::tui::chat::selection::TextMap,
    copies: Vec<Arc<str>>,
    focused: Vec<Arc<str>>,
    copying: Option<Receiver<&'static str>>,
    cancelled: [Arc<AtomicBool>; 5],
    rev: String,
    tab: usize,
    read: bool,
    hide: [bool; 5],
    pane: [Pane; 5],
    lists: [Vec<Item>; 4],
    loaded: [bool; 5],
    paths: Vec<(String, String)>,
    tree: Vec<Entry>,
    dirs: HashSet<String>,
    docs: HashMap<String, Doc>,
    file: String,
    player: Option<media::Player>,
    last: String,
    needle: String,
    source: Option<(usize, Item)>,
    changed: Vec<File>,
    rows: Arc<[diff::Row]>,
    syntax: diff::Syntax,
    viewed: HashSet<usize>,
    patch: diff::Layout,
    story: ui::Story,
    split_override: Option<bool>,
    prior: usize,
    prompt: Option<Prompt>,
    help: bool,
    help_scroll: usize,
    help_page: usize,
    pub(super) notice: String,
    errors: [String; 5],
    busy: [bool; 5],
    seq: [u64; 5],
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    narrow: bool,
    height: usize,
    max_scroll: usize,
}
impl Reader {
    fn new(project: Project) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            project,
            packet: None,
            targets: vec![],
            copy_map: Default::default(),
            copies: vec![],
            focused: vec![],
            copying: None,
            cancelled: Default::default(),
            rev: String::new(),
            tab: 0,
            read: true,
            hide: [false; 5],
            pane: Default::default(),
            lists: Default::default(),
            loaded: [false; 5],
            paths: vec![],
            tree: vec![],
            dirs: Default::default(),
            docs: Default::default(),
            file: String::new(),
            player: None,
            last: String::new(),
            needle: String::new(),
            source: None,
            changed: vec![],
            rows: Arc::default(),
            syntax: diff::Syntax::default(),
            viewed: HashSet::new(),
            patch: Default::default(),
            story: Default::default(),
            split_override: None,
            prior: 1,
            prompt: None,
            help: false,
            help_scroll: 0,
            help_page: 1,
            notice: String::new(),
            errors: Default::default(),
            busy: [false; 5],
            seq: [0; 5],
            tx,
            rx,
            narrow: false,
            height: 18,
            max_scroll: 0,
        }
    }
    fn request(&mut self, n: usize, job: Job) {
        if n == self.tab {
            self.notice.clear();
        }
        self.seq[n] += 1;
        let id = self.seq[n];
        self.busy[n] = true;
        self.errors[n].clear();
        self.cancelled[n].store(true, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.cancelled[n] = cancelled.clone();
        let project = self.project.clone();
        let tx = self.tx.clone();
        let rev = self.rev.clone();
        thread::spawn(move || {
            let result = match job {
                Job::Blob(name, id) => review::file(&project, &rev, name, &id, &cancelled),
                job => review::run(&project, job, &cancelled),
            };
            let _ = tx.send((n, id, result));
        });
    }
    pub(super) fn poll(&mut self) -> bool {
        let mut dirty = self
            .player
            .as_mut()
            .is_some_and(|p| p.poll(std::time::Instant::now()));
        dirty |= self.syntax.poll();
        if let Some(rx) = &self.copying {
            if let Ok(message) = rx.try_recv().or_else(|e| match e {
                mpsc::TryRecvError::Disconnected => Ok("Copy failed"),
                other => Err(other),
            }) {
                self.copying = None;
                self.notice = message.into();
                dirty = true;
            }
        }
        while let Ok((n, id, result)) = self.rx.try_recv() {
            if self.seq[n] != id {
                continue;
            }
            dirty = true;
            self.busy[n] = false;
            match result {
                Err(e) => {
                    self.errors[n] = e;
                    if n == self.tab {
                        self.notice.clear();
                    }
                }
                Ok(Data::Index(rev, paths, commits)) => {
                    self.rev = rev;
                    self.paths = paths;
                    self.tree.clear();
                    if self.paths.first().is_some_and(|(_, id)| id.is_empty()) {
                        self.notice = "GitHub web · pinned files".into();
                    }
                    self.loaded[0] = true;
                    if !commits.is_empty() && !self.loaded[3] && !self.busy[3] {
                        self.lists[3] = commits;
                        self.loaded[3] = true
                    }
                    self.player = None;
                    self.docs.clear();
                    self.last.clear();
                    self.dirs.clear();
                    let start = self
                        .paths
                        .iter()
                        .find(|p| p.0 == self.file)
                        .or_else(|| {
                            self.paths
                                .iter()
                                .find(|p| p.0.eq_ignore_ascii_case("README.md"))
                        })
                        .or_else(|| self.paths.iter().find(|p| p.0.ends_with(".rs")))
                        .or_else(|| self.paths.iter().find(|p| media::Kind::of(&p.0).is_none()))
                        .map(|p| p.0.clone());
                    if let Some(path) = start {
                        self.open(path)
                    } else if !self.paths.is_empty() {
                        // An all-media repo must not choose a decoder on the user's behalf.
                        self.file.clear();
                        self.rebuild();
                        self.hide[0] = false;
                        self.read = false;
                        self.notice = "Select a file to preview".into();
                    } else {
                        self.tree.clear();
                        self.file.clear();
                        self.errors[0] = "No readable files".into()
                    }
                }
                Ok(Data::Blob(name, lines)) => {
                    let markdown = name.to_lowercase().ends_with(".md");
                    if self.docs.len() >= 16
                        || self.docs.values().map(|d| d.lines.len()).sum::<usize>() + lines.len()
                            > 200_000
                    {
                        self.docs
                            .retain(|k, _| *k == self.last || k.eq_ignore_ascii_case("README.md"))
                    }
                    self.docs.insert(
                        name,
                        Doc {
                            lines,
                            markdown,
                            ..Default::default()
                        },
                    );
                }
                Ok(Data::List(t, v)) => {
                    self.story = Default::default();
                    if v.first()
                        .is_some_and(|item| item.meta.starts_with("GitHub web ·"))
                        && self.tab == t
                    {
                        self.notice = "GitHub web · summaries · o details".into();
                    }
                    self.lists[t] = v;
                    self.loaded[t] = true;
                    self.pane[t] = Pane::default();
                    if self.tab == t && self.prompt.as_ref().is_some_and(|p| p.kind == 'l') {
                        self.prompt_key(K::Home);
                    }
                }
                Ok(Data::Diff(t, item, v)) => {
                    self.source = Some((t, item));
                    self.changed = v;
                    self.viewed.clear();
                    self.loaded[4] = true;
                    self.pane[4] = Pane::default();
                    self.reparse();
                    if self.tab == 4 && self.prompt.as_ref().is_some_and(|p| p.kind == 'l') {
                        self.prompt_key(K::Home);
                    }
                }
            }
        }
        dirty
    }
    fn rebuild(&mut self) {
        self.tree.clear();
        let mut seen = HashSet::new();
        for (path, _) in &self.paths {
            let mut visible = true;
            for (level, (end, _)) in path.match_indices('/').enumerate() {
                let d = &path[..end];
                if seen.insert(d) {
                    self.tree.push(Entry {
                        name: d.into(),
                        dir: true,
                        depth: level,
                    })
                }
                if !self.dirs.contains(d) {
                    visible = false;
                    break;
                }
            }
            if visible {
                self.tree.push(Entry {
                    name: path.clone(),
                    dir: false,
                    depth: path.matches('/').count(),
                })
            }
        }
        self.pane[0].pos = self.pane[0].pos.min(self.tree.len().saturating_sub(1));
    }
    fn open(&mut self, name: String) {
        let Ok(index) = self.paths.binary_search_by(|p| p.0.cmp(&name)) else {
            return;
        };
        let mut changed = self.tree.is_empty();
        for (i, _) in name.match_indices('/') {
            changed |= self.dirs.insert(name[..i].into());
        }
        if changed {
            self.rebuild();
        }
        self.pane[0].pos = self.tree.iter().position(|v| v.name == name).unwrap_or(0);
        self.needle.clear();
        self.file = name.clone();
        if !name.eq_ignore_ascii_case("README.md") {
            self.last = name.clone()
        }
        self.cancelled[0].store(true, Ordering::Relaxed);
        self.seq[0] += 1;
        self.busy[0] = false;
        self.errors[0].clear();
        self.player = media::Kind::of(&name).map(|kind| {
            media::Player::load(
                self.project.clone(),
                self.rev.clone(),
                name.clone(),
                self.paths[index].1.clone(),
                kind,
                None,
            )
        });
        if self.player.is_none() && !self.docs.contains_key(&name) {
            self.request(0, Job::Blob(name, self.paths[index].1.clone()))
        }
    }
    fn indices(&self, t: usize) -> Vec<usize> {
        self.matching_indices(t, &self.pane[t].filter)
    }
    fn matching_indices(&self, t: usize, query: &str) -> Vec<usize> {
        let q = query.to_lowercase();
        if t == 0 {
            return (0..self.tree.len()).collect();
        }
        if t == 4 {
            return self
                .changed
                .iter()
                .enumerate()
                .filter(|(_, f)| q.is_empty() || f.name.to_lowercase().contains(&q))
                .map(|(i, _)| i)
                .collect();
        }
        self.lists[t]
            .iter()
            .enumerate()
            .filter(|(_, v)| {
                q.is_empty()
                    || format!("#{} {} {} {}", v.id, v.title, v.state, v.meta)
                        .to_lowercase()
                        .contains(&q)
            })
            .map(|(i, _)| i)
            .collect()
    }
    fn selected(&self, t: usize) -> Option<usize> {
        self.indices(t).get(self.pane[t].pos).copied()
    }
    fn clear_filter(&mut self) {
        // Removing the filter changes list coordinates only. Keep the
        // current document, scroll position and parsed diff intact.
        let t = self.tab;
        self.pane[t].pos = self.selected(t).unwrap_or(0);
        self.pane[t].filter.clear();
    }
    fn toggle_viewed(&mut self, index: usize) {
        if index < self.changed.len() && !self.viewed.insert(index) {
            self.viewed.remove(&index);
        }
    }

    fn reparse(&mut self) {
        (self.rows, self.syntax) = self
            .selected(4)
            .map(|i| {
                let file = &self.changed[i];
                let rows = Arc::from(diff::parse(file));
                let syntax = diff::Syntax::new(file, &rows);
                (rows, syntax)
            })
            .unwrap_or_default();
        self.patch = diff::Layout::default();
        // Establish logical jump positions even before the first frame.
        self.patch.hunks = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.label.starts_with("@@").then_some(i))
            .collect();
        self.pane[4].scroll = 0;
        self.pane[4].x = 0
    }
    fn detail(&self) -> Option<&Item> {
        if (1..=3).contains(&self.tab) {
            self.lists[self.tab].get(self.selected(self.tab)?)
        } else {
            None
        }
    }
    fn refresh(&mut self) {
        let t = self.tab;
        if self.busy[t] {
            return;
        }
        match t {
            0 => self.request(0, Job::Index),
            1..=3 => self.request(t, Job::List(t)),
            _ => {
                if let Some((kind, item)) = self.source.clone() {
                    self.request(4, Job::Diff(kind, item))
                }
            }
        }
    }
    fn compare(&mut self, kind: usize, item: Item) {
        if self.busy[4]
            && self
                .source
                .as_ref()
                .is_some_and(|(t, i)| *t == kind && i.id == item.id && i.head == item.head)
        {
            self.tab = 4;
            self.read = true;
            return;
        }
        self.source = Some((kind, item.clone()));
        self.tab = 4;
        self.read = true;
        self.changed.clear();
        self.rows = Arc::default();
        self.syntax = diff::Syntax::default();
        self.viewed.clear();
        self.patch = diff::Layout::default();
        self.pane[4] = Pane::default();
        self.loaded[4] = false;
        self.request(4, Job::Diff(kind, item))
    }
    fn sidebar_visible(&self) -> bool {
        !self.read || (!self.narrow && !self.hide[self.tab])
    }
    fn switch(&mut self, t: usize) {
        if t == 4 {
            if self.tab != 4 {
                self.prior = self.tab
            }
            if matches!(self.tab, 1 | 3) {
                if let Some(v) = self.detail().cloned() {
                    self.compare(self.tab, v);
                } else {
                    self.notice = "Select a loaded pull request or commit to compare".into();
                }
                return;
            }
            self.tab = 4;
            self.read = true;
            if self.source.is_none() {
                if let Some(item) = self.lists[3].first().cloned() {
                    self.compare(3, item);
                    return;
                }
                self.errors[4] = "Choose a pull request (2) or commit (4), then press d.".into()
            }
            return;
        }
        self.tab = t;
        self.read = t == 0 || self.hide[t];
        if !self.loaded[t] && !self.busy[t] {
            self.refresh()
        }
    }
    fn move_by(&mut self, delta: isize) {
        let t = self.tab;
        if !self.read {
            let len = self.indices(t).len();
            let p = &mut self.pane[t];
            let old = p.pos;
            p.pos = p
                .pos
                .saturating_add_signed(delta)
                .min(len.saturating_sub(1));
            if old == p.pos {
                return;
            }
            p.scroll = 0;
            if t == 4 {
                self.reparse()
            }
        } else if t == 0 {
            if let Some(d) = self.docs.get_mut(&self.file) {
                if d.markdown {
                    d.move_rendered(delta);
                    return;
                }
                d.move_source(delta);
            }
        } else {
            let p = &mut self.pane[t];
            p.scroll = p.scroll.saturating_add_signed(delta).min(self.max_scroll)
        }
    }
    fn open_reference(&mut self, idx: usize) {
        let Some((name, _)) = self.paths.get(idx) else {
            return;
        };
        let back = self.file.clone();
        let last = self.last.clone();
        self.open(name.clone());
        self.last = last;
        if let Some(player) = &mut self.player {
            player.back = Some(back);
        }
        self.read = true;
    }
    fn reference(&self) -> Option<usize> {
        let d = self.docs.get(&self.file).filter(|d| d.markdown)?;
        let raw = d.lines.get(d.pos)?;
        let index = d.index.get_or_init(|| ui::Index::new(&d.lines));
        if index.is_block(d.pos) {
            return None;
        }
        media::reference(&self.file, raw, &self.paths)
    }
    fn enter(&mut self) {
        if self.tab == 0 && self.read {
            if let Some(idx) = self.reference() {
                self.open_reference(idx);
            }
            return;
        }
        if self.tab == 0 && !self.read {
            if let Some(e) = self.tree.get(self.pane[0].pos) {
                let name = e.name.clone();
                if e.dir {
                    if !self.dirs.remove(&name) {
                        self.dirs.insert(name);
                    }
                    self.rebuild();
                    return;
                }
                self.open(name)
            }
        }
        self.read = true;
    }
    fn link(&self) -> String {
        let base = self.project.url().to_owned();
        if self.tab == 0 && !self.file.is_empty() && !self.rev.is_empty() {
            let file = format!("{base}/blob/{}/{}", self.rev, encode(&self.file));
            return match self.docs.get(&self.file) {
                Some(d) => format!("{file}#L{}", d.pos + 1),
                None => file,
            };
        }
        let pair = if self.tab == 4 {
            self.source.as_ref().map(|(k, v)| (*k, v))
        } else {
            self.detail().map(|v| (self.tab, v))
        };
        if let Some((t, item)) = pair {
            format!(
                "{base}/{}/{}{}",
                ["", "pull", "issues", "commit"][t],
                item.id,
                if t == 1 && self.tab == 4 {
                    "/files"
                } else {
                    ""
                }
            )
        } else {
            match self.tab {
                1 => format!("{base}/pulls"),
                2 => format!("{base}/issues"),
                3 => format!("{base}/commits"),
                _ => base,
            }
        }
    }
    fn filter_choices(
        &self,
        indices: &[usize],
        offset: usize,
        limit: usize,
    ) -> Vec<(usize, String)> {
        indices
            .iter()
            .enumerate()
            .skip(offset)
            .take(limit)
            .map(|(i, &n)| {
                let label = if self.tab == 4 {
                    self.changed[n].name.clone()
                } else {
                    let item = &self.lists[self.tab][n];
                    format!("{}  {}", ui::item_id(item), item.title)
                };
                (i, label)
            })
            .collect()
    }
    // Only allocate labels for the visible window. A search covering a whole
    // source file can have 100,000 matches.
    fn choices(&self, offset: usize, limit: usize) -> Vec<(usize, String)> {
        let Some(p) = &self.prompt else { return vec![] };
        let q = p.q.to_lowercase();
        let matches = |s: &str| q.is_empty() || s.to_lowercase().contains(&q);
        if p.kind == 'c' {
            return self
                .copies
                .iter()
                .enumerate()
                .filter(|(_, text)| matches(text))
                .skip(offset)
                .take(limit)
                .map(|(i, text)| {
                    let label = text
                        .lines()
                        .find(|s| !s.trim().is_empty())
                        .unwrap_or("")
                        .trim();
                    let n = i + 1;
                    let preview = if text.contains('\n') {
                        format!("{n}  {} lines · {label}", text.lines().count())
                    } else {
                        format!("{n}  {label}")
                    };
                    (i, preview)
                })
                .collect();
        }
        if p.kind == 'f' {
            return diff::matches(&self.rows, &p.q, offset, limit);
        }
        if p.kind == 't' {
            return self
                .paths
                .iter()
                .enumerate()
                .filter(|(_, v)| matches(&v.0))
                .skip(offset)
                .take(limit)
                .map(|(i, v)| (i, v.0.clone()))
                .collect();
        }
        if p.kind == 'l' {
            return self.filter_choices(&self.matching_indices(self.tab, &p.q), offset, limit);
        }
        if p.kind == 'g' {
            return self
                .related()
                .into_iter()
                .enumerate()
                .filter_map(|(i, (t, n))| {
                    let v = &self.lists[t][n];
                    let title = format!("{} {}  {}", ui::TABS[t], ui::item_id(v), v.title);
                    matches(&title).then_some((i, title))
                })
                .skip(offset)
                .take(limit)
                .collect();
        }
        let Some(d) = self.docs.get(&self.file) else {
            return vec![];
        };
        let line = q.parse::<usize>().ok();
        d.lines
            .iter()
            .enumerate()
            .filter(|(i, s)| match p.kind {
                ':' => line == Some(i + 1),
                '@' => symbol(s) && matches(s),
                _ => matches(s),
            })
            .skip(offset)
            .take(limit)
            .map(|(i, s)| {
                (
                    i,
                    format!(
                        "{:>5}  {}",
                        i + 1,
                        s.trim().chars().take(180).collect::<String>()
                    ),
                )
            })
            .collect()
    }
    fn related(&self) -> Vec<(usize, usize)> {
        let mut out = vec![];
        if let Some(cur) = self.detail() {
            for t in 1..=3 {
                for (i, v) in self.lists[t].iter().enumerate() {
                    if t == self.tab && v.id == cur.id {
                        continue;
                    }
                    if (t != 3 && mentions(cur, &v.id)) || (self.tab != 3 && mentions(v, &cur.id)) {
                        out.push((t, i))
                    }
                }
            }
        }
        out
    }
    // Draft queries only affect the picker. Commit the selection on Enter
    // so cancelling never resets the pane or reparses a large comparison.
    fn prompt_key(&mut self, k: K) {
        let next_pos = if k == K::Down {
            let next = self.prompt.as_ref().unwrap().pos + 1;
            if self.choices(next, 1).is_empty() {
                next - 1
            } else {
                next
            }
        } else {
            0
        };
        let p = self.prompt.as_mut().unwrap();
        match k {
            K::Esc => self.prompt = None,
            K::Home => p.pos = 0,
            K::Up => p.pos = p.pos.saturating_sub(1),
            K::Down => p.pos = next_pos,
            K::Backspace => {
                p.q.pop();
                p.pos = 0
            }
            K::Char(c) if p.q.len() < 400 && !c.is_control() => {
                p.q.push(c);
                p.pos = 0
            }
            K::Enter => {
                let pos = p.pos;
                let kind = p.kind;
                let q = p.q.clone();
                let Some((index, _)) = self.choices(pos, 1).pop() else {
                    return;
                };
                self.prompt = None;
                match kind {
                    'f' => {
                        if let Some((y, x)) = self.patch.locate(&self.rows, index, &q) {
                            self.pane[4].scroll = y;
                            self.pane[4].x = x;
                        }
                    }
                    'c' => {
                        self.copy(index);
                        return;
                    }
                    't' => {
                        self.switch(0);
                        self.open(self.paths[index].0.clone())
                    }
                    'l' => {
                        self.pane[self.tab] = Pane {
                            pos: index,
                            filter: q,
                            ..Default::default()
                        };
                        if self.tab == 4 {
                            self.reparse()
                        }
                    }
                    'g' => {
                        let (t, i) = self.related()[index];
                        self.switch(t);
                        self.pane[t] = Pane {
                            pos: i,
                            ..Default::default()
                        }
                    }
                    _ => {
                        if kind == '/' {
                            self.needle = q.to_lowercase()
                        }
                        if let Some(d) = self.docs.get_mut(&self.file) {
                            d.reveal(index);
                        }
                    }
                }
                self.read = true;
            }
            _ => {}
        }
    }
    fn copy(&mut self, index: usize) {
        if self.copying.is_some() {
            return;
        }
        if let Some(text) = self.copies.get(index) {
            self.notice = "Copying…".into();
            self.copying = Some(clipboard::send(text.clone()));
        }
    }
    fn key(&mut self, k: K) -> bool {
        self.notice.clear();
        if self.help {
            match k {
                K::Up | K::Char('k') => self.help_scroll = self.help_scroll.saturating_sub(1),
                K::Down | K::Char('j') => self.help_scroll = self.help_scroll.saturating_add(1),
                K::PageDown => self.help_scroll = self.help_scroll.saturating_add(self.help_page),
                K::PageUp => self.help_scroll = self.help_scroll.saturating_sub(self.help_page),
                K::Home => self.help_scroll = 0,
                K::End => self.help_scroll = usize::MAX,
                _ => {
                    self.help = false;
                    self.help_scroll = 0;
                }
            }
            return false;
        }
        if self.prompt.is_some() {
            self.prompt_key(k);
            return false;
        }
        let t = self.tab;
        if let Some(player) = self.player.as_mut().filter(|_| t == 0 && self.read) {
            let view = &mut player.graphics.view;
            let handled = match k {
                K::Enter if !view.full => {
                    view.full = true;
                    true
                }
                K::Char('f') => {
                    view.full = !view.full;
                    true
                }
                K::Esc if view.full && player.back.is_none() => {
                    view.full = false;
                    self.hide[0] = false;
                    self.read = false;
                    true
                }
                K::Char('+' | '=') => {
                    view.change(1);
                    true
                }
                K::Char('-') => {
                    view.change(-1);
                    true
                }
                K::Char('0') => {
                    view.reset();
                    true
                }
                K::Left if view.zoomed() => {
                    view.pan(-2, 0);
                    true
                }
                K::Right if view.zoomed() => {
                    view.pan(2, 0);
                    true
                }
                K::Up if view.zoomed() => {
                    view.pan(0, -2);
                    true
                }
                K::Down if view.zoomed() => {
                    view.pan(0, 2);
                    true
                }
                _ => false,
            };
            if handled {
                return false;
            }
            if matches!(k, K::Tab | K::Left | K::Char('b' | '1'..='5')) {
                view.full = false;
            }
            match k {
                K::Char(' ') => {
                    player.toggle();
                    return false;
                }
                K::Char('h' | 'k') | K::Up => {
                    player.step(-1);
                    return false;
                }
                K::Char('l' | 'j') | K::Down => {
                    player.step(1);
                    return false;
                }
                K::Home => {
                    player.step(-isize::MAX);
                    return false;
                }
                K::End => {
                    player.step(isize::MAX);
                    return false;
                }
                K::Esc if player.back.is_some() => {
                    if let Some(path) = player.back.take() {
                        self.open(path);
                    }
                    return false;
                }
                K::Char('R') if player.error.is_some() => {
                    let back = player.back.take();
                    let full = view.full;
                    let last = self.last.clone();
                    self.open(self.file.clone());
                    self.last = last;
                    if let Some(p) = &mut self.player {
                        p.back = back;
                        p.graphics.view.full = full;
                    }
                    return false;
                }
                K::Char(':' | '@' | '/') => return false,
                _ => {}
            }
        }
        match k {
            K::Char('c') if !self.copies.is_empty() && t != 4 => {
                if !self.focused.is_empty() {
                    self.copies = std::mem::take(&mut self.focused);
                }
                if self.copies.len() == 1 {
                    self.copy(0)
                } else {
                    self.prompt = Some(Prompt {
                        kind: 'c',
                        pos: 0,
                        q: String::new(),
                    });
                }
            }
            K::Char('q') => return true,
            K::Char('?') => self.help = true,
            K::Char(c @ '1'..='5') => self.switch(c as usize - '1' as usize),
            K::Char('R') => self.refresh(),
            K::Char('o') => {
                let url = self.link();
                self.notice = if super::github::launch(&url).is_ok() {
                    "Opening GitHub".into()
                } else {
                    url
                };
            }
            K::Char('d') if matches!(t, 1 | 3) => self.switch(4),
            K::Char('f') if t == 4 && !self.rows.is_empty() => {
                self.read = true;
                self.prompt = Some(Prompt {
                    kind: 'f',
                    pos: 0,
                    q: String::new(),
                });
            }
            K::Char('x') if t == 4 => {
                if let Some(index) = self.selected(4) {
                    self.toggle_viewed(index);
                }
            }
            K::Char('s') if t == 4 && self.patch.width >= diff::MIN_SPLIT => {
                let split = !self.patch.split;
                self.split_override =
                    (split != (self.patch.width >= diff::AUTO_SPLIT)).then_some(split);
                self.read = true;
            }
            K::Char('b') => {
                // A narrow pane swaps list and detail. Keep the user's wide
                // layout preference independent of these temporary swaps.
                if self.narrow {
                    self.read = !self.read;
                } else {
                    let collapse = self.sidebar_visible();
                    self.hide[t] = collapse;
                    self.read = collapse;
                }
            }
            K::Tab => {
                self.hide[t] = false;
                self.read = !self.read
            }
            K::Esc | K::Left if self.read => {
                self.hide[t] = false;
                self.read = false;
                self.needle.clear()
            }
            K::Esc => {
                if !self.pane[t].filter.is_empty() {
                    self.clear_filter();
                } else if t == 4 {
                    self.switch(self.prior);
                    self.read = true
                } else if t != 0 {
                    self.switch(0)
                } else {
                    return true;
                }
            }
            K::Right | K::Enter => self.enter(),
            K::Char('j') | K::Down => self.move_by(1),
            K::Char('k') | K::Up => self.move_by(-1),
            K::PageDown => self.move_by(self.height as isize),
            K::PageUp => self.move_by(-(self.height as isize)),
            K::Home => self.move_by(-isize::MAX),
            K::End => self.move_by(isize::MAX),
            K::Char(c @ ('h' | 'l')) => {
                let step = if c == 'h' { -12 } else { 12 };
                if t == 0 {
                    if let Some(d) = self.docs.get_mut(&self.file).filter(|d| !d.markdown) {
                        d.x = d.x.saturating_add_signed(step)
                    }
                } else if t == 4 {
                    self.pane[4].x = self.pane[4]
                        .x
                        .saturating_add_signed(step)
                        .min(self.patch.max_pan)
                }
            }
            K::Char(c @ ('[' | ']')) if t == 4 => {
                let read = self.read;
                self.read = false;
                self.move_by(if c == '[' { -1 } else { 1 });
                self.read = read
            }
            K::Char(c @ ('n' | 'p')) if t == 4 => {
                let p = &mut self.pane[4];
                let next = self.patch.jump(p.scroll, c == 'n');
                if let Some(i) = next {
                    p.scroll = i;
                    self.read = true
                }
            }
            K::Char('r') if t == 0 => {
                let path = if self.file.eq_ignore_ascii_case("README.md") {
                    self.last.clone()
                } else {
                    self.paths
                        .iter()
                        .find(|v| v.0.eq_ignore_ascii_case("README.md"))
                        .map(|v| v.0.clone())
                        .unwrap_or_default()
                };
                if path.is_empty() {
                    self.notice = "No previous file or root README.md".into()
                } else {
                    self.open(path);
                    self.read = true
                }
            }
            K::Char('z') if t == 0 && self.read => {
                if let Some(d) = self.docs.get_mut(&self.file) {
                    d.toggle_fold(d.pos);
                }
            }
            K::Char('m') if t == 0 && self.file.to_lowercase().ends_with(".md") => {
                if let Some(d) = self.docs.get_mut(&self.file) {
                    d.markdown = !d.markdown;
                    d.reveal(d.pos);
                }
            }
            K::Char(c @ ('n' | 'N')) if t == 0 && !self.needle.is_empty() => {
                if let Some(d) = self.docs.get_mut(&self.file) {
                    let len = d.lines.len();
                    for n in 1..=len {
                        let i = (d.pos + if c == 'n' { n } else { len - n }) % len;
                        if d.lines[i].to_lowercase().contains(&self.needle) {
                            d.reveal(i);
                            self.read = true;
                            break;
                        }
                    }
                }
            }
            K::Char(c @ ('/' | 't' | ':' | '@' | 'g'))
                if matches!(c, '/' | 't') || t == 0 || c == 'g' =>
            {
                if c == 'g' {
                    if !(1..=3).contains(&t) {
                        return false;
                    }
                    for i in 1..=3 {
                        if !self.loaded[i] && !self.busy[i] {
                            self.request(i, Job::List(i))
                        }
                    }
                }
                let kind = if c == '/' && t != 0 { 'l' } else { c };
                self.prompt = Some(Prompt {
                    kind,
                    pos: if kind == 'l' && !self.pane[t].filter.is_empty() {
                        self.pane[t].pos
                    } else {
                        0
                    },
                    q: if kind == 'l' {
                        self.pane[t].filter.clone()
                    } else {
                        String::new()
                    },
                })
            }
            _ => {}
        }
        false
    }
}
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_./~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}
fn mentions(item: &Item, id: &str) -> bool {
    [&item.title, &item.body]
        .into_iter()
        .flat_map(|text| text.split('#').skip(1))
        .any(|s| s.split(|c: char| !c.is_ascii_digit()).next() == Some(id))
}
fn symbol(s: &str) -> bool {
    let text = s.trim_start();
    text.starts_with('#') && !text.starts_with("#[")
        || text.split_whitespace().take(5).any(|w| {
            matches!(
                w,
                "fn" | "struct"
                    | "enum"
                    | "impl"
                    | "trait"
                    | "type"
                    | "const"
                    | "mod"
                    | "class"
                    | "def"
                    | "function"
                    | "interface"
                    | "func"
            )
        })
}
#[cfg(test)]
mod tests;
