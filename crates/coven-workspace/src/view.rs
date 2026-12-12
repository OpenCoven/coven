//! Shared workspace controller. Poll on the UI thread. Workers return data only.
use crate::{
    board::Board,
    reader::Reader,
    review::{Section, Snapshot},
    Problem, Scope, Target, Timeline,
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Esc,
    Left,
    Right,
    Up,
    Down,
    Enter,
    Backspace,
    Tab,
    PageUp,
    PageDown,
    Char(char),
}
use std::{
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

type Inspection = (u64, Target, Result<Snapshot, Problem>);

#[derive(Default)]
pub struct View {
    pub timeline: Timeline,
    pub open: bool,
    pub scroll: u16,
    pub reader: Reader,
    #[cfg(feature = "local-layout")]
    layout_request: Option<crate::board::local::Pending>,
    command_revision: u64,
    generation: u64,
    pending: Option<Receiver<Inspection>>,
    pub displayed: Option<(Target, Result<Snapshot, Problem>)>,
    checked: Option<Instant>,
    pub board: Board,
    pub section: Option<Section>,
    pub reading: bool,
    proposal: Option<String>,
    pub command: Option<String>,
    pub notice: Option<&'static str>,
}

impl View {
    pub fn bind_scope(&mut self, scope: Scope) {
        self.reader = Reader::default();
        self.board = Board::default();
        self.section = None;
        self.proposal = None;
        self.command = None;
        self.reading = false;
        self.notice = None;
        self.timeline.bind(scope);
        self.invalidate();
    }
    pub fn invalidate(&mut self) {
        self.reader.close();
        #[cfg(feature = "local-layout")]
        self.layout_request.take();
        self.generation += 1;
        self.displayed = None;
        self.checked = None;
        self.scroll = 0;
    }
    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.command = None;
        self.section = None;
        self.reading = false;
        self.notice = None;
        self.invalidate();
    }
    pub fn step(&mut self, delta: isize) {
        self.timeline.step(delta);
        self.invalidate();
    }
    pub fn poll(&mut self, home: Option<&Path>) -> bool {
        if !self.open {
            return false;
        }
        let Some(target) = self.timeline.selected().cloned() else {
            return false;
        };
        let mut changed = false;
        if let Some(answer) = self.reader.poll() {
            self.notice = answer.err();
            self.scroll = 0;
            changed = true;
        }
        if self
            .displayed
            .as_ref()
            .is_some_and(|(old, _)| old != &target)
        {
            self.invalidate();
            changed = true;
        }
        // Keep only one read in flight. A late result from a previous
        // selection or opening of this view can never replace its contents.
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Err(TryRecvError::Empty) => return changed,
                Ok((generation, scope, result))
                    if generation == self.generation && scope == target =>
                {
                    if let (Ok(snapshot), Some(section)) = (&result, self.section) {
                        let initial = self.board.records().is_empty();
                        self.board.replace(snapshot);
                        self.reader.sync(&target.scope, self.board.records());
                        // Only a refreshed, authorized snapshot can accept a proposed view.
                        #[cfg(feature = "local-layout")]
                        if let Some(result) = crate::board::local::Pending::poll(
                            &mut self.layout_request,
                            &mut self.board,
                        ) {
                            match result {
                                Ok(()) => {
                                    self.notice = Some("Local layout · U undo");
                                    self.reader.close();
                                    self.reading = false;
                                    self.scroll = 0;
                                }
                                Err(message) => self.notice = Some(message),
                            }
                        }
                        if initial {
                            self.board.section(section);
                        }
                    } else if result.is_err() {
                        #[cfg(feature = "local-layout")]
                        self.layout_request.take();
                        // A reset board can later reuse a revision number. A
                        // command typed under the old authorization must not
                        // survive to address that new list.
                        self.command = None;
                        self.reading = false;
                        self.notice = None;
                        self.reader = Reader::default();
                        self.board = Board::default();
                        self.proposal = None;
                    }
                    self.displayed = Some((target, result));
                    self.checked = Some(Instant::now());
                    self.pending = None;
                    return true;
                }
                _ => self.pending = None,
            }
        }
        if self
            .checked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        {
            return changed;
        }
        let (tx, rx) = mpsc::channel();
        let generation = self.generation;
        let home = home.map(Path::to_owned);
        let expanded = self.section.is_some();
        let proposal = self.proposal.clone();
        self.pending = Some(rx);
        std::thread::spawn(move || {
            let result = home
                .as_deref()
                .ok_or(Problem::Disconnected)
                .and_then(|path| target.snapshot(path, expanded, proposal.as_deref()));
            let _ = tx.send((generation, target, result));
        });
        changed
    }

    pub fn paste(&mut self, text: &str) {
        if let Some(input) = &mut self.command {
            let room = 512usize.saturating_sub(input.chars().count());
            input.extend(text.chars().filter(|c| !c.is_control()).take(room));
        }
    }
    pub fn key(&mut self, key: Input) {
        self.notice = None;
        #[cfg(feature = "local-layout")]
        if self.layout_request.take().is_some() && key == Input::Esc {
            self.notice = Some("Cancelled");
            return;
        }
        if let Some(input) = &mut self.command {
            match key {
                Input::Esc => self.command = None,
                Input::Backspace => {
                    input.pop();
                }
                Input::Char(c) if !c.is_control() && input.chars().count() < 512 => input.push(c),
                Input::Enter => {
                    let command = self.command.take().unwrap_or_default();
                    if self.command_revision != self.board.revision() {
                        self.notice = Some("Records changed · retry command");
                        return;
                    }
                    #[cfg(feature = "local-layout")]
                    if let Some(instruction) = command.strip_prefix("/ai ") {
                        match crate::board::local::Pending::start(&self.board, instruction) {
                            Ok(job) => {
                                self.layout_request = Some(job);
                                self.notice = Some("Local layout…   Esc Cancel");
                            }
                            Err(message) => self.notice = Some(message),
                        }
                        return;
                    }
                    if let Some(url) = command.strip_prefix("/open ") {
                        self.notice = self.reader.open(url).err();
                    } else if let Some(query) = command.strip_prefix("/find ") {
                        self.notice = self.reader.find(query).err();
                    } else if let Some(id) = command.strip_prefix("/decision ") {
                        if !id.is_empty()
                            && id.len() <= 128
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        {
                            self.proposal = Some(id.to_string());
                            self.section = Some(Section::Change);
                            self.board.section(Section::Change);
                            self.invalidate();
                        } else {
                            self.notice = Some("Invalid proposal ID")
                        }
                    } else {
                        self.notice = self.board.compose(&command).err();
                        if self.notice.is_none() {
                            self.reader.close();
                        }
                    }
                    self.reading = false;
                    self.scroll = 0;
                }
                _ => {}
            }
            return;
        }
        self.command_revision = self.board.revision();
        match key {
            Input::Esc if self.reader.cancel() => self.notice = Some("Cancelled"),
            Input::Esc | Input::Tab if self.reader.active => {
                self.reader.close();
                self.scroll = 0;
            }
            Input::Char('o' | 'O') if self.section.is_some() => {
                self.command = Some("/open ".into())
            }
            Input::Char('f' | 'F') if self.reader.active => self.command = Some("/find ".into()),
            Input::Char('[' | ']') if self.section.is_some() => {
                self.reader
                    .history(if key == Input::Char('[') { -1 } else { 1 });
                self.scroll = 0;
            }
            Input::Char('b' | 'B') if self.section.is_some() => {
                self.notice = self.reader.browse().err()
            }
            Input::Char('p' | 'P') if self.reader.active => {
                self.notice = self.reader.pin().err().or(Some("Pinned in this view"))
            }
            Input::Char('x' | 'X') if self.reader.active => self.reader.remove_pin(),
            Input::Enter if self.reader.active => self.notice = self.reader.follow().err(),
            Input::Up | Input::Down if self.reader.active => {
                self.reader.step(if key == Input::Up { -1 } else { 1 });
                self.scroll = 0;
            }
            Input::Enter if self.reading && self.section.is_some() => {
                if let Some(record) = self.board.selected() {
                    self.reader.local(record);
                    self.scroll = 0;
                }
            }
            Input::Esc if self.reading => {
                self.reading = false;
                self.scroll = 0;
            }
            Input::Esc if self.section.is_some() => {
                self.section = None;
                self.scroll = 0;
            }
            Input::Esc | Input::Char('q') => self.toggle(),
            Input::Left => self.step(-1),
            Input::Right => self.step(1),
            Input::Char(c @ '1'..='4') => {
                self.reader.close();
                let section = Section::ALL[c as usize - '1' as usize];
                if self.section.is_none() {
                    self.invalidate();
                }
                self.section = Some(section);
                if !self.board.records().is_empty() {
                    self.board.section(section);
                }
                self.reading = false;
                self.scroll = 0;
            }
            Input::Char('/') if self.section.is_some() => self.command = Some("/".into()),
            Input::Char('u' | 'U') if self.section.is_some() => {
                self.reader.close();
                self.board.undo();
                self.reading = false;
                self.scroll = 0;
            }
            Input::Enter | Input::Tab if self.section.is_some() => {
                self.reading = !self.reading;
                self.scroll = 0;
            }
            Input::Up | Input::Down if self.section.is_some() && !self.reading => {
                self.board.step(if key == Input::Up { -1 } else { 1 });
                self.scroll = 0;
            }
            Input::Up => self.scroll = self.scroll.saturating_sub(1),
            Input::Down => self.scroll = self.scroll.saturating_add(1),
            Input::PageUp => self.scroll = self.scroll.saturating_sub(10),
            Input::PageDown => self.scroll = self.scroll.saturating_add(10),
            Input::Char('r' | 'R') => self.invalidate(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_of_access_discards_in_progress_commands_and_stale_results() {
        let target = crate::tests::target();
        let mut view = View::default();
        view.bind_scope(target.scope.clone());
        view.timeline.observe(
            &target.scope.session,
            &target.event,
            target.seq,
            "output",
            Some("codex\ntext"),
        );
        view.toggle();
        view.key(Input::Char('2'));
        view.key(Input::Char('/'));
        view.paste("pick 1");
        assert_eq!(view.command.as_deref(), Some("/pick 1"));
        let (tx, rx) = mpsc::channel();
        view.pending = Some(rx);
        tx.send((view.generation, target, Err(Problem::Denied)))
            .unwrap();
        assert!(view.poll(None));
        assert!(view.command.is_none());
        assert!(matches!(view.displayed, Some((_, Err(Problem::Denied)))));
        assert!(view.board.records().is_empty());
        assert!(!view.reader.active);
    }
}
