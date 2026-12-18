use super::super::codiff::{self, States, Words};
use super::File;
use crate::tui::chat::highlight::Lang;
use ratatui::text::Span;
use std::ops::Range;
use std::sync::{mpsc, Arc, OnceLock};

#[derive(Debug, Default)]
pub struct Row {
    pub label: String,
    pub left: Option<(usize, String)>,
    pub right: Option<(usize, String)>,
    pub change: bool,
    run_start: bool,
    words: OnceLock<Box<Words>>,
}

// The low bit selects the added side. Only context's new coordinate is
// offered, regardless of which presentation is active.
pub(super) fn matches(
    rows: &[Row],
    query: &str,
    offset: usize,
    limit: usize,
) -> Vec<(usize, String)> {
    rows.iter()
        .enumerate()
        .flat_map(|(index, row)| {
            [&row.left, &row.right]
                .into_iter()
                .enumerate()
                .filter_map(move |(side, cell)| {
                    if !row.change && side == 0 {
                        return None;
                    }
                    let (n, text) = cell.as_ref()?;
                    let byte = text.find(query)?;
                    let sign = if !row.change {
                        " "
                    } else if side == 0 {
                        "−"
                    } else {
                        "+"
                    };
                    Some((index * 2 + side, n, sign, text, byte))
                })
        })
        .skip(offset)
        .take(limit)
        .map(|(key, n, sign, text, byte)| {
            let start = text[..byte]
                .char_indices()
                .rev()
                .nth(12)
                .map_or(0, |(i, _)| i);
            let lead = if start == 0 { "" } else { "…" };
            let snippet: String = text[start..].chars().take(140).collect();
            (key, format!("{sign}{n:>5}  {lead}{snippet}"))
        })
        .collect()
}

impl Row {
    pub fn paint(
        &self,
        plus: bool,
        crop: Range<usize>,
        syntax: &Syntax,
        index: usize,
    ) -> Vec<Span<'static>> {
        let cell = if plus { &self.right } else { &self.left };
        let Some((_, text)) = cell else {
            return vec![];
        };
        let mut state = syntax.seeds.get(index).copied().unwrap_or_default()[usize::from(plus)];
        let mut ranges = &[][..];
        if let (true, Some((_, old)), Some((_, new))) = (self.change, &self.left, &self.right) {
            let pair = self
                .words
                .get_or_init(|| Box::new(codiff::changed_words(old, new)));
            ranges = if plus { &pair.1 } else { &pair.0 };
        }
        codiff::spans(text, crop, syntax.lang, &mut state, ranges, plus)
    }
}

// Only lexer seeds scale with the file. Compute them away from the event
// loop for large patches. Discard the receiver on file changes so a late
// result can never recolor a different file.
#[derive(Default)]
pub(super) struct Syntax {
    lang: Option<Lang>,
    seeds: Vec<States>,
    pending: Option<mpsc::Receiver<Vec<States>>>,
}

impl Syntax {
    pub fn new(file: &File, rows: &Arc<[Row]>) -> Self {
        let Some(lang) = codiff::language(&file.name) else {
            return Self::default();
        };
        let mut syntax = Self {
            lang: Some(lang),
            ..Self::default()
        };
        if file.patch.len() <= 8192 && rows.len() <= 256 {
            syntax.seeds = Self::scan(rows, lang, false);
        } else {
            let (tx, rx) = mpsc::channel();
            let rows = Arc::clone(rows);
            if std::thread::Builder::new()
                .name("diff-syntax".into())
                .spawn(move || {
                    let _ = tx.send(Self::scan(&rows, lang, true));
                })
                .is_ok()
            {
                syntax.pending = Some(rx);
            }
        }
        syntax
    }
    fn scan(rows: &Arc<[Row]>, lang: Lang, background: bool) -> Vec<States> {
        let mut seeds = Vec::with_capacity(rows.len());
        let mut states = States::default();
        for (i, row) in rows.iter().enumerate() {
            if background && i % 32 == 0 && Arc::strong_count(rows) == 1 {
                break;
            }
            if row.label.starts_with("@@") {
                states = States::default();
            }
            seeds.push(states);
            for (state, cell) in states.iter_mut().zip([&row.left, &row.right]) {
                if let Some((_, text)) = cell {
                    codiff::advance(text, lang, state);
                }
            }
        }
        seeds
    }
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(seeds) => self.seeds = seeds,
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {}
        }
        self.pending = None;
        true
    }
}

pub fn parse(f: &File) -> Vec<Row> {
    let mut rows = vec![];
    let mut left = vec![];
    let mut right = vec![];
    let (mut a, mut b) = (0usize, 0usize);
    let (mut adds, mut dels) = (0, 0);
    fn flush(out: &mut Vec<Row>, l: &mut Vec<(usize, String)>, r: &mut Vec<(usize, String)>) {
        let n = l.len().max(r.len());
        let (mut x, mut y) = (l.drain(..), r.drain(..));
        for index in 0..n {
            out.push(Row {
                run_start: index == 0,
                left: x.next(),
                right: y.next(),
                change: true,
                ..Default::default()
            })
        }
    }
    let mut in_hunk = false;
    for line in f.patch.lines() {
        if !in_hunk && (line.starts_with("--- ") || line.starts_with("+++ ")) {
            continue;
        }
        if let Some(v) = line.strip_prefix("@@ ") {
            in_hunk = true;
            flush(&mut rows, &mut left, &mut right);
            let mut nums = v
                .split_whitespace()
                .take(2)
                .filter_map(|s| s.get(1..)?.split(',').next()?.parse().ok());
            a = nums.next().unwrap_or(0);
            b = nums.next().unwrap_or(0);
            rows.push(Row {
                label: line.into(),
                ..Default::default()
            })
        } else if let Some(s) = line.strip_prefix('-') {
            // Codiff pairs a removal run only with the additions immediately following it.
            if !right.is_empty() {
                flush(&mut rows, &mut left, &mut right);
            }
            left.push((a, s.into()));
            a = a.saturating_add(1);
            dels += 1
        } else if let Some(s) = line.strip_prefix('+') {
            right.push((b, s.into()));
            b = b.saturating_add(1);
            adds += 1
        } else if let Some(s) = line.strip_prefix(' ') {
            flush(&mut rows, &mut left, &mut right);
            rows.push(Row {
                left: Some((a, s.into())),
                right: Some((b, s.into())),
                ..Default::default()
            });
            a = a.saturating_add(1);
            b = b.saturating_add(1)
        } else if line.starts_with('\\') {
            flush(&mut rows, &mut left, &mut right);
            rows.push(Row {
                label: line.into(),
                ..Default::default()
            })
        }
    }
    flush(&mut rows, &mut left, &mut right);
    let msg = if rows.is_empty() {
        "No text patch supplied · binary, rename or omitted file · o GitHub"
    } else if (adds, dels) != (f.add, f.del) {
        "Partial patch · counts differ · o GitHub"
    } else {
        ""
    };
    if !msg.is_empty() {
        rows.insert(
            0,
            Row {
                label: msg.into(),
                ..Default::default()
            },
        )
    }
    rows
}

// A presentation row refers to the parsed patch. Reflow changes only this
// small index, never the original text, line numbers or patch ordering.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Side {
    Both,
    Minus,
    Plus,
}

#[derive(Clone, Copy)]
pub(super) struct DisplayRow {
    pub index: usize,
    pub side: Side,
    pub start: usize,
    pub end: usize,
}

#[derive(Default)]
pub(super) struct Layout {
    pub lines: Vec<DisplayRow>,
    pub hunks: Vec<usize>,
    pub split: bool,
    pub max_pan: usize,
    pub digits: usize,
    pub width: usize,
    // Preserve which half of a replacement and which wrapped fragment
    // were in focus through a temporary switch to the split layout.
    anchor: Option<(usize, DisplayRow)>,
}

pub(super) const MIN_SPLIT: usize = codiff::MIN_SPLIT as usize;
pub(super) const AUTO_SPLIT: usize = codiff::AUTO_SPLIT as usize;

impl Layout {
    pub fn locate(&mut self, rows: &[Row], key: usize, q: &str) -> Option<(usize, usize)> {
        use unicode_width::UnicodeWidthStr;
        let i = key / 2;
        let row = rows.get(i)?;
        let (cell, side) = if key % 2 == 1 {
            (&row.right, Side::Plus)
        } else {
            (&row.left, Side::Minus)
        };
        let text = &cell.as_ref()?.1;
        let byte = text.find(q)?;
        let y = self.lines.iter().position(|r| {
            r.index == i
                && (self.split
                    || ((r.side == Side::Both || r.side == side)
                        && r.start <= byte
                        && (byte < r.end || r.start == r.end)))
        })?;
        self.anchor = None;
        let col = text[..byte].width();
        let x = if self.split && col + q.width() > (self.width / 2).saturating_sub(self.digits + 5)
        {
            col.saturating_sub(4).min(self.max_pan)
        } else {
            0
        };
        Some((y, x))
    }
    pub fn compact(&self) -> bool {
        self.width < MIN_SPLIT
    }

    pub fn gutter(&self) -> usize {
        if self.compact() {
            self.digits + 4
        } else {
            self.digits * 2 + 5
        }
    }

    pub fn jump(&self, scroll: usize, forward: bool) -> Option<usize> {
        if forward {
            self.hunks
                .get(self.hunks.partition_point(|&n| n <= scroll))
                .copied()
        } else {
            self.hunks
                .partition_point(|&n| n < scroll)
                .checked_sub(1)
                .map(|i| self.hunks[i])
        }
    }

    pub fn reflow(
        &mut self,
        rows: &[Row],
        width: usize,
        preference: Option<bool>,
        scroll: &mut usize,
    ) {
        use unicode_width::UnicodeWidthStr;
        let split = preference.unwrap_or(width >= AUTO_SPLIT) && width >= MIN_SPLIT;
        if self.width == width && self.split == split {
            return;
        }
        let anchor = self
            .anchor
            .filter(|(at, _)| *at == *scroll)
            .map(|(_, line)| line)
            .or_else(|| self.lines.get(*scroll).copied());
        self.width = width;
        self.split = split;
        self.lines.clear();
        self.hunks.clear();
        self.max_pan = 0;
        self.digits = rows
            .iter()
            .flat_map(|r| [&r.left, &r.right])
            .flatten()
            .map(|(n, _)| *n)
            .max()
            .unwrap_or(1)
            .to_string()
            .len()
            .max(2);
        let space = width.saturating_sub(self.gutter()).max(1);
        let mut i = 0;
        while i < rows.len() {
            let r = &rows[i];
            if r.label.starts_with("@@") {
                self.hunks.push(self.lines.len());
            }
            if split {
                for (n, cell) in [&r.left, &r.right].into_iter().enumerate() {
                    if let Some((_, text)) = cell {
                        let available =
                            (width / 2 + n * (width % 2)).saturating_sub(self.digits + 4);
                        self.max_pan = self.max_pan.max(text.width().saturating_sub(available));
                    }
                }
                self.lines.push(DisplayRow {
                    index: i,
                    side: Side::Both,
                    start: 0,
                    end: 0,
                });
            } else if r.change {
                // Unified patches show the entire removal block before additions.
                let end = i
                    + 1
                    + rows[i + 1..]
                        .iter()
                        .take_while(|r| r.change && !r.run_start)
                        .count();
                for side in [Side::Minus, Side::Plus] {
                    for (offset, row) in rows[i..end].iter().enumerate() {
                        let c = if side == Side::Minus {
                            &row.left
                        } else {
                            &row.right
                        };
                        if let Some((_, text)) = c {
                            self.wrap(i + offset, side, text, space);
                        }
                    }
                }
                i = end;
                continue;
            } else {
                self.wrap(i, Side::Both, r.left.as_ref().map_or("", |v| &v.1), space);
            }
            i += 1;
        }
        if let Some(old) = anchor {
            *scroll = self
                .lines
                .iter()
                .enumerate()
                .filter(|(_, v)| v.index == old.index)
                .min_by_key(|(_, v)| {
                    (
                        v.side != old.side,
                        v.start > old.start,
                        old.start.abs_diff(v.start),
                    )
                })
                .map_or(0, |(i, _)| i);
            self.anchor = Some((*scroll, old));
        }
    }

    fn wrap(&mut self, index: usize, side: Side, text: &str, width: usize) {
        use ratatui::text::Span;
        use unicode_width::UnicodeWidthStr;
        let mut start = 0;
        let mut cursor = 0;
        let mut used = 0;
        // Prefer a nearby space, retaining every byte of indentation and code.
        let mut boundary = None;
        for g in Span::raw(text).styled_graphemes(ratatui::style::Style::default()) {
            let cells = g.symbol.width();
            if used + cells > width && used > 0 {
                let (end, consumed) = boundary
                    .take()
                    .filter(|&(_, n)| n >= width / 2 && used + cells - n <= width)
                    .unwrap_or((cursor, used));
                self.lines.push(DisplayRow {
                    index,
                    side,
                    start,
                    end,
                });
                start = end;
                used -= consumed;
            }
            used += cells;
            cursor += g.symbol.len();
            if g.symbol == " " {
                boundary = Some((cursor, used));
            }
        }
        self.lines.push(DisplayRow {
            index,
            side,
            start,
            end: text.len(),
        });
    }
}
