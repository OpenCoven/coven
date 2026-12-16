use super::*;
use std::process::{Command, Stdio};

pub(super) const SUGGESTIONS: [&str; 3] =
    ["OpenCoven/coven", "zed-industries/gpui", "ratatui/ratatui"];

#[derive(Default)]
pub(super) struct View {
    pub library: library::Library,
    pub library_index: Option<usize>,
    pub tree: Option<usize>,
    pub filter: String,
    pub restore: Option<usize>,
}

impl Browser {
    pub(in crate::tui::chat) fn for_home(
        home: Option<&std::path::Path>,
        root: Option<&std::path::Path>,
    ) -> Self {
        Self {
            shelf: pages::Shelf::load(home, root),
            panel: session::Panel {
                home: home.map(std::path::Path::to_owned),
                root: root.and_then(|p| crate::project::canonical_project_root(p).ok()),
                ..Default::default()
            },
            project_view: View {
                library: library::Library::load(home),
                ..View::default()
            },
            ..Self::default()
        }
    }
    fn position(&self) -> Option<library::Location> {
        Some(library::Location::new(
            self.github.current()?,
            self.github.reader().index(),
        ))
    }
    pub(super) fn record_position(&mut self) {
        if let Some(p) = self.position() {
            self.project_view.library.record(p);
        }
    }
    pub(in crate::tui::chat) fn save_positions(&mut self) {
        self.capture_cursor();
        self.flush_pages();
        self.record_position();
        if self.project_view.library.flush().is_err() {
            self.notice = "Could not save local reading history".into();
        }
    }
    pub(in crate::tui::chat) fn open_project(&mut self, project: Project) {
        self.go(Tab::GitHub);
        self.record_position();
        self.project_view.library_index = None;
        self.project_view.restore = project.line().map(|n| n - 1);
        self.notice = self.github.open(project).err().unwrap_or_default().into();
    }
    pub(in crate::tui::chat) fn project_input(&mut self, input: &str) {
        match input.trim().parse() {
            Ok(project) => self.open_project(project),
            Err(e) => self.notice = e.into(),
        }
    }
    pub(super) fn arrived(&mut self, result: Result<(), &'static str>) {
        self.doc_top = 0;
        self.scroll = 0;
        self.anchor = None;
        let restore = self.project_view.restore.take();
        if self.github.failed() {
            self.notice = format!(
                "{} · T retry · W browser",
                result.err().unwrap_or("Unavailable")
            );
            return;
        }
        self.project_view.tree = None;
        self.project_view.filter.clear();
        if result.is_ok() {
            if let Some(index) =
                restore.or_else(|| self.project_view.library.position(self.github.current()?))
            {
                self.github.select(index);
            }
        }
        self.notice = result.err().unwrap_or_default().into();
        self.record_position();
    }
    pub(super) fn open_saved(&mut self, index: usize) {
        let Some(p) = self.project_view.library.entries().nth(index).cloned() else {
            return;
        };
        self.project_input(&p.url);
        self.project_view.restore = Some(p.index);
    }
    pub(super) fn library_key(&mut self, key: K) {
        let i = self.project_view.library_index.unwrap_or_default();
        match key {
            K::Esc | K::Char('b') => self.project_view.library_index = None,
            K::Enter => self.open_saved(i),
            K::Up | K::Char('k') => self.project_step(-1),
            K::Down | K::Char('j') => self.project_step(1),
            K::Delete => {
                self.project_view.library.remove(i);
                self.project_step(0);
                if self.project_view.library.flush().is_err() {
                    self.notice = "Could not save library".into();
                }
            }
            K::Char('o') => {
                self.project_view.library_index = None;
                self.start(Mode::Project);
            }
            _ => {}
        }
    }
    pub(super) fn entries(&self) -> Vec<usize> {
        let query = if self.mode == Some(Mode::Filter) {
            &self.input
        } else {
            &self.project_view.filter
        };
        let query = query.trim().to_lowercase();
        self.github
            .listing()
            .iter()
            .enumerate()
            .filter(|(_, item)| query.is_empty() || item.text.to_lowercase().contains(&query))
            .map(|(i, _)| i)
            .collect()
    }
    pub(super) fn filter_files(&mut self, query: &str) {
        self.project_view.filter = query.to_owned();
        if let Some(&first) = self.entries().first() {
            if self.github.directory() {
                self.github.select(first);
            } else {
                self.project_view.tree = Some(first);
            }
        } else {
            self.notice = "No files · / filter · Esc clear".into();
        }
    }
    pub(super) fn project_step(&mut self, d: isize) {
        let shift = |i: usize, n: usize| i.saturating_add_signed(d).min(n.saturating_sub(1));
        if let Some(i) = &mut self.project_view.library_index {
            *i = shift(*i, self.project_view.library.entries().count());
        } else if self.github.current().is_none() {
            self.suggestion = shift(self.suggestion, SUGGESTIONS.len());
            self.github.step(0);
        } else if self.github.directory() || self.project_view.tree.is_some() {
            let entries = self.entries();
            let cursor = self
                .project_view
                .tree
                .unwrap_or(self.github.reader().index());
            let index = entries
                .iter()
                .position(|&i| i == cursor)
                .unwrap_or_default();
            if let Some(&id) = entries.get(shift(index, entries.len())) {
                self.github.step(0);
                if self.github.directory() {
                    self.github.select(id);
                } else {
                    self.project_view.tree = Some(id);
                }
            }
        } else {
            self.github.step(d);
        }
    }
    pub(super) fn open_entry(&mut self, i: usize) {
        if self.github.directory() {
            self.github.select(i);
        }
        self.record_position();
        self.notice = self.github.open_entry(i).err().unwrap_or_default().into();
    }
    pub(super) fn project_activate(&mut self) {
        if self.github.failed() {
            self.notice = self.github.reload().err().unwrap_or_default().into();
        } else if self.github.current().is_none() {
            self.project_input(SUGGESTIONS[self.suggestion]);
        } else if self.github.directory() || self.project_view.tree.is_some() {
            let i = self
                .project_view
                .tree
                .unwrap_or(self.github.reader().index());
            if self.entries().contains(&i) {
                self.open_entry(i);
            }
        } else {
            self.step(1);
        }
    }
    pub(super) fn project_key(&mut self, key: K) -> bool {
        if self.github.failed()
            && !matches!(
                key,
                K::Char('w' | 't' | 'o' | '[' | ']' | 'b' | '0'..='8' | '?' | 'q')
                    | K::Enter
                    | K::Backspace
                    | K::Esc
                    | K::F(2)
                    | K::Tab
                    | K::BackTab
            )
        {
            self.notice = "T retry · W browser · Esc return".into();
            return true;
        }
        match key {
            K::Char('x') => self.select_source(),
            K::Char('a')
                if self.github.current().is_some()
                    && !self.github.directory()
                    && self.project_view.tree.is_none() =>
            {
                if self.anchor.take().is_none() {
                    self.anchor = Some(self.github.reader().index());
                    self.notice = "Range start · move to last row · X review · A clear".into();
                }
            }
            K::Esc if self.anchor.is_some() => self.anchor = None,
            K::Char('o') => self.start(Mode::Project),
            K::Char('/') if !self.github.listing().is_empty() => self.start(Mode::Filter),
            K::Char('/') => self.start(Mode::Project),
            K::Char('f') => {
                self.project_view.tree = None;
                self.project_view.filter.clear();
                self.start(Mode::Find);
            }
            K::Char(':') if self.github.numbered() => {
                self.project_view.tree = None;
                self.start(Mode::Line);
            }
            K::Char('v') if self.github.current().is_some() => self.start(Mode::Branch),
            K::Char('r') if self.github.directory() => {
                self.notice = self.github.open_readme().err().unwrap_or_default().into();
                if self.github.reader().busy() {
                    self.record_position();
                }
            }
            K::Char('t') if self.github.url().is_some() => {
                self.record_position();
                self.notice = self.github.reload().err().unwrap_or_default().into();
            }
            K::Backspace if !self.github.failed() => {
                self.record_position();
                self.notice = self.github.parent().err().unwrap_or_default().into();
            }
            K::Backspace | K::Char('[' | ']') => {
                self.record_position();
                self.project_view.tree = None;
                self.project_view.filter.clear();
                self.anchor = None;
                self.github
                    .history(if key == K::Char(']') { 1 } else { -1 });
                self.doc_top = 0;
            }
            K::Left if !self.github.directory() && !self.github.listing().is_empty() => {
                self.project_view.tree = self
                    .github
                    .listing()
                    .iter()
                    .position(|e| e.link.as_ref().map(|u| u.as_str()) == self.github.current());
            }
            K::Right if self.project_view.tree.is_some() => {
                self.project_view.tree = None;
                self.project_view.filter.clear();
            }
            K::Esc if self.github.failed() => self.github.history(0),
            K::Esc if !self.project_view.filter.is_empty() => self.project_view.filter.clear(),
            K::Esc if self.project_view.tree.is_some() => self.project_view.tree = None,
            K::Char('p') => {
                if let Some(p) = self.position() {
                    self.notice = self.project_view.library.toggle(p).into();
                    self.save_positions();
                }
            }
            K::Char('b') => {
                self.record_position();
                self.project_view.library_index = Some(0);
            }
            K::Home => self.step(isize::MIN),
            K::End => self.step(isize::MAX),
            K::Char('w') => {
                let url = self.project_url();
                self.notice = match launch(&url) {
                    Ok(()) => format!("Opening {url}"),
                    Err(_) => format!("Open {url}"),
                };
            }
            _ => return false,
        }
        true
    }
    pub(super) fn project_url(&self) -> String {
        if self.github.numbered() && !self.github.reader().busy() && !self.github.failed() {
            if let Some(url) = self.github.current() {
                return format!("{url}#L{}", self.github.reader().index() + 1);
            }
        }
        self.github
            .url()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("https://github.com/{}", SUGGESTIONS[self.suggestion]))
    }
}
// Only the validated GitHub URL reaches the platform handler, never a shell.
fn launch(url: &str) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut cmd = Command::new("/usr/bin/open");
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new("rundll32.exe");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut cmd = Command::new("xdg-open");
    let mut child = cmd
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
