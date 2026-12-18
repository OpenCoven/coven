use super::File;
#[derive(Debug, Default)]
pub struct Row {
    pub label: String,
    pub left: Option<(usize, String)>,
    pub right: Option<(usize, String)>,
    pub change: bool,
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
        for _ in 0..n {
            out.push(Row {
                left: x.next(),
                right: y.next(),
                change: true,
                ..Default::default()
            })
        }
    }
    for line in f.patch.lines() {
        if let Some(v) = line.strip_prefix("@@ ") {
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

pub(super) const MIN_SPLIT: usize = 56;
pub(super) const AUTO_SPLIT: usize = 96;

impl Layout {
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
                let end = i + rows[i..].iter().take_while(|r| r.change).count();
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
