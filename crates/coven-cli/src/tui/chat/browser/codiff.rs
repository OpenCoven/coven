//! Codiff's terminal word diff and replacement pairing, adapted for Coven's
//! read-only sources, palette, Unicode wrapping and evidence boundaries.
//! https://github.com/nkzw-tech/codiff at 2d57f4c001d8, crates/codiff/src/tui
//! See highlight.rs (changed_words), rows.rs (push_lines) and view.rs.
// The MIT License (MIT)
//
// Copyright (c) 2026 Nakazawa Tech
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.

use super::wrap::wrap;
use crate::theme::{reader as palette, Surface};
use crate::tui::chat::highlight::{tokenize, tokenizer_for, Lang, Role, TokenizerState};
use crate::tui::chat::selection::TextMap;
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    Frame,
};
use similar::{ChangeTag, TextDiff};
use std::{ops::Range, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

pub(super) const MIN_SPLIT: u16 = 56;
pub(super) const AUTO_SPLIT: u16 = 96;
pub(super) fn split(width: u16, preference: Option<bool>) -> bool {
    width >= MIN_SPLIT && preference.unwrap_or(width >= AUTO_SPLIT)
}

const MIN_WORD_SIMILARITY: f32 = 0.5;
pub(super) type Words = (Vec<Range<usize>>, Vec<Range<usize>>);
pub(super) type States = [TokenizerState; 2];

/// The byte ranges of words that differ between a deleted line and the added line
/// paired with it, or nothing when the lines are mostly rewritten.
pub(super) fn changed_words(old: &str, new: &str) -> Words {
    // Bound adversarial or minified input before segmentation and Myers.
    if old == new || old.len() + new.len() > 4096 {
        return Words::default();
    }
    let left: Vec<_> = old.split_word_bounds().take(257).collect();
    let right: Vec<_> = new.split_word_bounds().take(257).collect();
    if left.len().max(right.len()) > 256 || left.len() * right.len() > 16384 {
        return Words::default();
    }
    let diff = TextDiff::from_slices(&left, &right);
    if diff.ratio() < MIN_WORD_SIMILARITY {
        return (Vec::new(), Vec::new());
    }
    let (mut old_at, mut new_at) = (0, 0);
    let (mut old_ranges, mut new_ranges): (Vec<Range<usize>>, Vec<Range<usize>>) =
        (Vec::new(), Vec::new());
    let push = |ranges: &mut Vec<Range<usize>>, range: Range<usize>| match ranges.last_mut() {
        Some(last) if last.end == range.start => last.end = range.end,
        _ => ranges.push(range),
    };
    for change in diff.iter_all_changes() {
        let length = change.value().len();
        match change.tag() {
            ChangeTag::Equal => {
                old_at += length;
                new_at += length;
            }
            ChangeTag::Delete => {
                push(&mut old_ranges, old_at..old_at + length);
                old_at += length;
            }
            ChangeTag::Insert => {
                push(&mut new_ranges, new_at..new_at + length);
                new_at += length;
            }
        }
    }
    (old_ranges, new_ranges)
}

pub(super) fn language(path: &str) -> Option<Lang> {
    tokenizer_for(path.rsplit('.').next()?)
}

// A diff has two independent lexer streams. A deletion must never put the
// added side into a block comment (or vice versa).
pub(super) fn advance(text: &str, lang: Lang, state: &mut TokenizerState) {
    if text.len() <= 4096 {
        tokenize(text, lang, state);
    } else {
        *state = TokenizerState::default();
    }
}

// Overlay changed byte ranges on syntax without ever splitting a grapheme.
// The crop is relative to the full source line, including wrapped fragments.
pub(super) fn spans(
    text: &str,
    crop: Range<usize>,
    lang: Option<Lang>,
    state: &mut TokenizerState,
    changes: &[Range<usize>],
    added: bool,
) -> Vec<Span<'static>> {
    let syntax = if let Some(lang) = lang.filter(|_| text.len() <= 4096) {
        tokenize(text, lang, state)
    } else {
        *state = TokenizerState::default();
        Vec::new()
    };
    if changes.is_empty() && syntax.is_empty() {
        return vec![Span::raw(text[crop].to_owned())];
    }
    let mut spans = Vec::new();
    let mut tokens = syntax.iter();
    let mut end = 0;
    let mut role = Role::Default;
    let mut edits = changes.iter().peekable();
    let mut start = crop.start;
    let mut current = Style::default();
    for (offset, g) in text[crop.clone()].grapheme_indices(true) {
        let at = offset + crop.start;
        while end <= at {
            let Some(token) = tokens.next() else { break };
            end += token.text.len();
            role = token.role;
        }
        while edits.peek().is_some_and(|r| r.end <= at) {
            edits.next();
        }
        let style = if edits.peek().is_some_and(|r| r.start < at + g.len()) {
            Style::default()
                .fg(palette::fg())
                .bg(palette::changed_word(added))
                .bold()
                .underlined()
        } else {
            match role {
                Role::Keyword | Role::Attribute => Style::default().fg(palette::lav()).bold(),
                Role::String | Role::Number => Style::default().fg(palette::ring()),
                Role::Comment => Style::default().fg(palette::faint()).italic(),
                _ => Style::default(),
            }
        };
        if style != current {
            if start < at {
                spans.push(Span::styled(text[start..at].to_owned(), current));
            }
            start = at;
            current = style;
        }
    }
    if start < crop.end {
        spans.push(Span::styled(text[start..crop.end].to_owned(), current));
    }
    spans
}

// A session may contain receipts, attribution, a truncated patch or a
// single hunk. Keep non-code lines full width even in the paired layout.
#[derive(Default)]
pub(super) struct Excerpt {
    rows: Vec<Vec<Cell>>,
    pub split: bool,
    first_edit: Option<usize>,
}
struct Cell {
    x: u16,
    width: u16,
    line: Line<'static>,
    skip: u16,
    full: Option<Arc<str>>,
}
impl Excerpt {
    // The source attribution and hunk headers remain reachable with Home.
    // On a shallow pane open on the change instead of a screenful of IDs.
    pub fn initial_scroll(&self, height: u16) -> u16 {
        let Some(start) = self.first_edit else {
            return 0;
        };
        if start + usize::from(!self.split) < usize::from(height) {
            return 0;
        }
        start
            .saturating_sub(usize::from(height) / 3)
            .min(u16::MAX.into()) as u16
    }
    pub fn len(&self) -> usize {
        self.rows.len()
    }
    fn column(&mut self, start: usize, x: u16, width: u16, line: Line<'static>, marker: bool) {
        let lines = wrap(line, usize::from(width), false);
        let full = (lines.len() > 1).then(|| {
            let mut text = lines.iter().map(Line::to_string).collect::<String>();
            if marker {
                text.remove(0);
            }
            Arc::<str>::from(text)
        });
        for (n, line) in lines.into_iter().enumerate() {
            if start + n == self.rows.len() {
                self.rows.push(Vec::new());
            }
            self.rows[start + n].push(Cell {
                x,
                width,
                line,
                skip: u16::from(n == 0 && marker),
                full: full.clone(),
            });
        }
    }
    pub fn draw(&self, f: &mut Frame, area: Rect, top: u16, map: &mut TextMap) {
        map.managed = true;
        for (y, row) in self
            .rows
            .iter()
            .skip(top.into())
            .take(area.height.into())
            .enumerate()
        {
            let y = area.y + y as u16;
            if self.split && row.first().is_some_and(|cell| cell.width != area.width) {
                f.buffer_mut().set_string(
                    area.x + area.width / 2,
                    y,
                    "│",
                    Style::default().fg(palette::edge()),
                );
            }
            for cell in row {
                let r = Rect::new(area.x + cell.x, y, cell.width, 1);
                f.render_widget(&cell.line, r);
                let text = cell.line.to_string();
                let hit = Rect::new(r.x + cell.skip, r.y, r.width - cell.skip, 1);
                map.register(r.x, hit, &text[cell.skip as usize..], cell.full.clone(), "");
            }
        }
    }
}

// Preserve the evidence's original order and header lines, even for
// incomplete patches and unstructured excerpts. Only decorate the text.
pub(super) fn excerpt(label: &str, detail: &str, hunk: usize, width: u16, split: bool) -> Excerpt {
    let path = label.rsplit_once(" · ").map_or(label, |(path, _)| path);
    let mut lang = language(path);
    let mut states = States::default();
    let mut at = 0;
    let mut out = Excerpt {
        split,
        ..Excerpt::default()
    };
    let left = width / 2;
    let right = width.saturating_sub(left + 1);
    let mut input = detail.lines().peekable();
    let mut in_patch = false;
    while let Some(&s) = input.peek() {
        if s.starts_with("@@") {
            at += 1;
            states = States::default();
            in_patch = true;
        }
        if s.starts_with("diff --git ") {
            in_patch = false;
            lang = language(path);
        }
        if !in_patch {
            if let Some(name) = s.strip_prefix("+++ ") {
                lang = language(name).or(lang);
            }
        }
        let header = !in_patch && (s.starts_with("+++ ") || s.starts_with("--- "));
        if hunk != 0 && at != hunk {
            input.next();
            continue;
        }
        if !header && s.starts_with(['+', '-']) {
            out.first_edit.get_or_insert(out.rows.len());
            let mut removed = Vec::new();
            let mut added = Vec::new();
            while let Some(v) = input.next_if(|v| v.starts_with('-')) {
                removed.push(&v[1..]);
            }
            while let Some(v) = input.next_if(|v| v.starts_with('+')) {
                added.push(&v[1..]);
            }
            let marks: Vec<_> = removed
                .iter()
                .zip(&added)
                .map(|(a, b)| changed_words(a, b))
                .collect();
            let mut paint = |text: &str, plus: bool, index: usize| {
                let (sign, ink, bg) = if plus {
                    ("+", palette::ring(), palette::addition())
                } else {
                    ("-", palette::dim(), Surface::Card.color())
                };
                let ranges = marks
                    .get(index)
                    .map_or(&[][..], |(a, b)| if plus { b } else { a });
                let mut parts = vec![Span::styled(sign, Style::default().fg(ink).bold().bg(bg))];
                parts.extend(spans(
                    text,
                    0..text.len(),
                    lang,
                    &mut states[usize::from(plus)],
                    ranges,
                    plus,
                ));
                Line::from(parts).style(Style::default().fg(ink).bg(bg))
            };
            if split {
                for i in 0..removed.len().max(added.len()) {
                    let start = out.len();
                    if let Some(text) = removed.get(i) {
                        out.column(start, 0, left, paint(text, false, i), true);
                    }
                    if let Some(text) = added.get(i) {
                        out.column(start, left + 1, right, paint(text, true, i), true);
                    }
                }
            } else {
                for (side, run) in [removed, added].into_iter().enumerate() {
                    for (i, text) in run.into_iter().enumerate() {
                        out.column(out.len(), 0, width, paint(text, side == 1, i), true);
                    }
                }
            }
            continue;
        }
        input.next();
        let start = out.len();
        if split
            && !in_patch
            && s.starts_with("--- ")
            && input.peek().is_some_and(|line| line.starts_with("+++ "))
        {
            let after = input.next().unwrap();
            let heading = Style::default().fg(palette::lav()).bold();
            out.column(start, 0, left, Line::styled(s.to_owned(), heading), false);
            out.column(
                start,
                left + 1,
                right,
                Line::styled(after.to_owned(), heading),
                false,
            );
            lang = language(&after[4..]).or(lang);
        } else if s.starts_with("@@") || header {
            out.column(
                start,
                0,
                width,
                Line::styled(s.to_owned(), Style::default().fg(palette::lav()).bold()),
                false,
            );
        } else if in_patch && s.starts_with(' ') {
            let mut context =
                |i: usize| Line::from(spans(s, 0..s.len(), lang, &mut states[i], &[], false));
            if split {
                out.column(start, 0, left, context(0), true);
                out.column(start, left + 1, right, context(1), true);
            } else {
                out.column(start, 0, width, context(1), true);
                if let Some(l) = lang {
                    advance(s, l, &mut states[0]);
                }
            }
        } else {
            out.column(start, 0, width, Line::raw(s.to_owned()), false);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_changed_words_of_similar_lines() {
        let (old, new) = changed_words("let total = price * 2;", "let total = price * quantity;");
        assert_eq!(
            (
                &"let total = price * 2;"[old[0].clone()],
                &"let total = price * quantity;"[new[0].clone()]
            ),
            ("2", "quantity")
        );
        assert_eq!(
            changed_words("fn a() {}", "struct Completely { different: u8 }"),
            (Vec::new(), Vec::new())
        );
    }

    #[test]
    fn session_excerpt_keeps_evidence_and_hunk_order_in_both_layouts() {
        let detail="Harness report · unverified\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -4 +4 @@\n-let n = 41;\n+let n = 42;\n@@ -6 +6 @@\n context\n[truncated]";
        let unified = excerpt("src/lib.rs · Reported", detail, 0, 90, false);
        let text = unified
            .rows
            .iter()
            .map(|r| r[0].line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(text, detail);
        assert_eq!(unified.initial_scroll(10), 0);
        assert_eq!(unified.initial_scroll(4), 3);
        let wide = excerpt("src/lib.rs · Reported", detail, 0, 100, true);
        assert_eq!(wide.rows[1][0].line.to_string(), "--- a/src/lib.rs");
        assert_eq!(wide.rows[1][1].line.to_string(), "+++ b/src/lib.rs");
        let split = excerpt("src/lib.rs · Reported", detail, 1, 100, true);
        assert_eq!(split.len(), 2);
        assert_eq!(split.rows[0][0].width, 100);
        let cells = &split.rows[1];
        assert_eq!(cells.len(), 2);
        for (i, n) in ["41", "42"].into_iter().enumerate() {
            assert_eq!(
                cells[i].line.to_string(),
                detail.lines().nth(4 + i).unwrap()
            );
            assert!(cells[i].line.spans.iter().any(|s| s.content == n
                && s.style
                    .add_modifier
                    .contains(ratatui::style::Modifier::UNDERLINED)));
        }
    }

    #[test]
    fn oversized_pairs_skip_word_diff_and_unicode_crops_do_not_split_clusters() {
        assert_eq!(changed_words(&"x ".repeat(2048), "x"), Words::default());
        assert_eq!(
            changed_words(&"x ".repeat(130), &"y ".repeat(130)),
            Words::default()
        );
        let text = "e\u{301}👩‍💻flag";
        let parts = spans(
            text,
            0..text.len(),
            Some(Lang::Rust),
            &mut TokenizerState::default(),
            &[1..2, 4..7],
            true,
        );
        assert_eq!(parts[0].content, "e\u{301}👩‍💻");
        assert_eq!(Line::from(parts).to_string(), text);
    }
}
