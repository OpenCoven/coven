//! Indentation folds are presentation state. Source coordinates, search,
//! links and bookmarks always refer to the original file.
use super::Doc;
use std::collections::BTreeSet;

pub(super) struct Folds {
    // Exclusive end for each parent. A zero denotes a leaf.
    ends: Vec<usize>,
    closed: BTreeSet<usize>,
    visible: Vec<usize>,
}

impl Folds {
    pub fn new(lines: &[String]) -> Self {
        let mut ends = vec![0; lines.len()];
        let mut stack: Vec<(usize, usize)> = vec![];
        let mut last = 0;
        // A blank line doesn't start or end a fold. Leave trailing blanks
        // visible, including the separator before the next declaration.
        for (i, raw) in lines.iter().enumerate() {
            let body = raw.trim_start();
            if body.is_empty() {
                continue;
            }
            let indent = raw.len() - body.len();
            while stack.last().is_some_and(|&(_, level)| level >= indent) {
                let (parent, _) = stack.pop().unwrap();
                if last > parent {
                    ends[parent] = last + 1;
                }
            }
            stack.push((i, indent));
            last = i;
        }
        for (parent, _) in stack {
            if last > parent {
                ends[parent] = last + 1;
            }
        }
        Self {
            ends,
            closed: BTreeSet::new(),
            visible: vec![],
        }
    }

    pub fn children(&self, line: usize) -> Option<usize> {
        self.ends.get(line)?.checked_sub(line + 1)
    }

    pub fn closed(&self, line: usize) -> bool {
        self.closed.contains(&line)
    }

    fn rebuild(&mut self) {
        self.visible.clear();
        if self.closed.is_empty() {
            return;
        }
        let mut i = 0;
        let mut folds = self.closed.iter().copied().peekable();
        while i < self.ends.len() {
            self.visible.push(i);
            while folds.peek().is_some_and(|&v| v < i) {
                folds.next();
            }
            i = if folds.peek() == Some(&i) {
                self.ends[i]
            } else {
                i + 1
            };
        }
    }

    pub fn count(&self) -> usize {
        if self.closed.is_empty() {
            self.ends.len()
        } else {
            self.visible.len()
        }
    }
    pub fn index(&self, line: usize) -> usize {
        if self.closed.is_empty() {
            line
        } else {
            self.visible.partition_point(|v| *v < line)
        }
    }
    pub fn source(&self, index: usize) -> usize {
        if self.closed.is_empty() {
            index
        } else {
            self.visible[index]
        }
    }
}

impl Doc {
    pub(super) fn toggle_fold(&mut self, line: usize) {
        if self.markdown {
            return;
        }
        let folds = self.folds.get_or_insert_with(|| Folds::new(&self.lines));
        if folds.children(line).is_none() {
            return;
        }
        if !folds.closed.remove(&line) {
            folds.closed.insert(line);
        }
        self.pos = line;
        folds.rebuild();
    }

    pub(super) fn reveal(&mut self, line: usize) {
        self.pos = line;
        self.part = 0;
        self.x = 0;
        if let Some(folds) = self.folds.as_mut() {
            let before = folds.closed.len();
            folds
                .closed
                .retain(|&parent| line <= parent || line >= folds.ends[parent]);
            if folds.closed.len() != before {
                folds.rebuild();
            }
        }
    }

    pub(super) fn move_source(&mut self, delta: isize) {
        if self.lines.is_empty() {
            return;
        }
        let folds = self.folds.get_or_insert_with(|| Folds::new(&self.lines));
        let index = folds
            .index(self.pos)
            .saturating_add_signed(delta)
            .min(folds.count().saturating_sub(1));
        self.pos = folds.source(index);
    }
}
