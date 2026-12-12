//! The undo stack holds views over the current records, never old evidence.
use crate::review::{Record, Section, Snapshot};
use crate::Scope;

#[derive(Clone, Debug, PartialEq, Eq)]
enum Filter {
    All,
    Unresolved,
    Keys(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Layout {
    order: Vec<Section>,
    filter: Filter,
    compact: bool,
    selected: Option<String>,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            order: Section::ALL.to_vec(),
            filter: Filter::All,
            compact: false,
            selected: None,
        }
    }
}

#[derive(Default)]
pub struct Board {
    scope: Option<Scope>,
    records: Vec<Record>,
    layout: Layout,
    history: Vec<Layout>,
    revision: u64,
}

impl Board {
    pub fn revision(&self) -> u64 {
        self.revision
    }
    pub fn compact(&self) -> bool {
        self.layout.compact
    }
    pub fn records(&self) -> &[Record] {
        &self.records
    }
    pub fn unresolved(&self) -> usize {
        self.records
            .iter()
            .filter(|r| r.status.unresolved())
            .count()
    }
    pub fn replace(&mut self, snapshot: &Snapshot) {
        if self.scope.as_ref() != Some(&snapshot.target.scope) {
            self.history.clear();
            self.layout = Layout::default();
            self.scope = Some(snapshot.target.scope.clone());
            self.revision += 1;
        }
        if self.records != snapshot.records {
            self.records.clone_from(&snapshot.records);
            self.revision += 1;
        }
        self.resolve();
    }
    pub fn visible(&self) -> Vec<usize> {
        match &self.layout.filter {
            Filter::Keys(keys) => keys
                .iter()
                .filter_map(|key| self.records.iter().position(|r| r.key == *key))
                .collect(),
            filter => self
                .layout
                .order
                .iter()
                .flat_map(|s| {
                    self.records.iter().enumerate().filter_map(move |(i, r)| {
                        (r.section == *s && (*filter == Filter::All || r.status.unresolved()))
                            .then_some(i)
                    })
                })
                .collect(),
        }
    }
    /// Keep comparisons inside the selected layout. A separate Ward decision never
    /// becomes an approval of the displayed file, even when both are visible.
    pub fn comparison(&self) -> Vec<&Record> {
        let Some(selected) = self.selected().filter(|r| r.section == Section::Change) else {
            return vec![];
        };
        self.visible()
            .into_iter()
            .map(|i| &self.records[i])
            .filter(|r| r.section == Section::Change && r.key != selected.key)
            .collect()
    }
    pub fn selected(&self) -> Option<&Record> {
        let key = self.layout.selected.as_deref()?;
        self.records.iter().find(|r| r.key == key)
    }
    fn resolve(&mut self) {
        let visible = self.visible();
        if !visible
            .iter()
            .any(|&i| Some(&self.records[i].key) == self.layout.selected.as_ref())
        {
            self.layout.selected = visible.first().map(|&i| self.records[i].key.clone());
        }
    }
    pub fn step(&mut self, delta: isize) {
        let visible = self.visible();
        let Some(pos) = visible
            .iter()
            .position(|&i| Some(&self.records[i].key) == self.layout.selected.as_ref())
        else {
            return;
        };
        let i = visible[pos.saturating_add_signed(delta).min(visible.len() - 1)];
        self.layout.selected = Some(self.records[i].key.clone());
        self.revision += 1;
    }
    fn apply(&mut self, layout: Layout) {
        if self.history.len() >= 64 {
            self.history.remove(0);
        }
        self.history
            .push(std::mem::replace(&mut self.layout, layout));
        self.resolve();
        self.revision += 1;
    }
    pub fn section(&mut self, section: Section) {
        self.apply(Layout {
            order: vec![section],
            compact: self.compact(),
            ..Layout::default()
        });
    }
    pub fn undo(&mut self) {
        if let Some(layout) = self.history.pop() {
            self.layout = layout;
            self.resolve();
            self.revision += 1;
        }
    }
    pub fn compose(&mut self, command: &str) -> Result<(), &'static str> {
        let mut next = self.layout.clone();
        let keys = |titles: &[&str]| {
            self.records
                .iter()
                .filter(|r| titles.contains(&r.title))
                .map(|r| r.key.clone())
                .collect::<Vec<_>>()
        };
        let words = command.split_whitespace().collect::<Vec<_>>();
        match words.as_slice() {
            ["/reset" | "/all"] => next = Layout::default(),
            ["/undo"] => {
                self.undo();
                return Ok(());
            }
            ["/compact"] => next.compact = !next.compact,
            ["/unresolved"] => {
                next.order = Section::ALL.to_vec();
                next.filter = Filter::Unresolved;
            }
            ["/put", "signals", "first"] => {
                next.filter = Filter::All;
                next.order = vec![
                    Section::Signals,
                    Section::Handoff,
                    Section::Change,
                    Section::Sources,
                ];
                next.selected = None;
            }
            ["/compare", "context", "and", "receipt"] => {
                let context = keys(&["Context"]);
                let receipts = keys(&["Write receipt"]);
                if context.is_empty() || receipts.is_empty() {
                    return Err("No matching context and receipt");
                }
                next.filter = Filter::Keys([context, receipts].concat());
                next.selected = None;
            }
            ["/add", "diff"] => {
                let mut selected = self
                    .visible()
                    .into_iter()
                    .map(|i| self.records[i].key.clone())
                    .collect::<Vec<_>>();
                for key in keys(&["Diff"]) {
                    if !selected.contains(&key) {
                        selected.push(key)
                    }
                }
                if selected.is_empty() {
                    return Err("No diff available");
                }
                next.filter = Filter::Keys(selected);
            }
            ["/pick", ids @ ..] if !ids.is_empty() && ids.len() <= self.records.len() => {
                let mut selected = vec![];
                for id in ids {
                    let row = id
                        .parse::<usize>()
                        .ok()
                        .and_then(|n| n.checked_sub(1))
                        .and_then(|i| self.records.get(i))
                        .ok_or("Unknown record")?;
                    if selected.contains(&row.key) {
                        return Err("Duplicate record");
                    }
                    selected.push(row.key.clone());
                }
                next.filter = Filter::Keys(selected);
                next.selected = None;
            }
            _ => return Err("Try /unresolved, /pick 1 2, /compact or /reset"),
        }
        self.apply(next);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        review::Status,
        tests::{answer, target},
    };
    fn snapshot() -> Snapshot {
        let target = target();
        Snapshot {
            reply: target.read(&answer()).unwrap(),
            target,
            records: ["Context", "Diff", "Write receipt", "Sign-in"]
                .into_iter()
                .enumerate()
                .map(|(i, title)| Record {
                    key: i.to_string(),
                    title,
                    status: Status::Review,
                    section: Section::ALL[i.min(2)],
                    detail: "current".into(),
                })
                .collect(),
        }
    }
    #[test]
    fn undo_only_reinstates_layout_and_selection() {
        let mut data = snapshot();
        let mut board = Board::default();
        board.replace(&data);
        board.compose("/compare context and receipt").unwrap();
        assert_eq!(board.visible(), [0, 2]);
        board.compose("/add diff").unwrap();
        assert_eq!(board.visible(), [0, 2, 1]);
        board.compose("/unresolved").unwrap();
        data.records[2].status = Status::Observed;
        data.records.remove(0);
        board.replace(&data);
        let before = board.revision();
        assert_eq!(board.unresolved(), 2);
        board.undo();
        assert!(board.revision() > before);
        assert_eq!(board.visible(), [1, 0]);
        assert_eq!(board.selected().unwrap().status, Status::Observed);
        board.compose("/reset").unwrap();
        assert_eq!(board.visible(), [0, 1, 2]);
    }
    #[test]
    fn malformed_layouts_leave_history_untouched() {
        let mut board = Board::default();
        board.replace(&snapshot());
        board.compose("/pick 03 02").unwrap();
        let revision = board.revision();
        for bad in [
            "/pick",
            "/pick 0",
            "/pick 1 01",
            "/pick 1 9",
            "/put grants first",
            "/reset now",
        ] {
            assert!(board.compose(bad).is_err());
            assert_eq!(board.revision(), revision);
            assert_eq!(board.visible(), [2, 1]);
        }
        board.undo();
        assert_eq!(board.visible(), [0, 1, 2, 3]);
    }
}

#[cfg(feature = "local-layout")]
pub(crate) mod local;
