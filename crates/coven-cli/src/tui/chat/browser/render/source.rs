//! Wrap only visible source lines. GitHub's token hints refer to sanitized byte
//! ranges, independent of the terminal width, selection and line-number gutter.
use super::*;
use coven_workspace::reader::github::{Highlight, Token};
use std::ops::Range;
use unicode_width::UnicodeWidthChar;

fn wraps(text: &str, width: usize) -> Vec<Range<usize>> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut cols = 0;
    for (i, c) in text.char_indices() {
        let n = c.width().unwrap_or_default();
        if cols + n > width && i > start {
            lines.push(start..i);
            start = i;
            cols = 0;
        }
        cols += n;
    }
    lines.push(start..text.len());
    lines
}

fn content<'a>(text: &'a str, range: Range<usize>, colors: &[Highlight]) -> Vec<Span<'a>> {
    let mut spans = vec![];
    let mut at = range.start;
    for hint in colors {
        let start = at.max(hint.bytes.start);
        let end = range.end.min(hint.bytes.end);
        if start >= end {
            continue;
        }
        if at < start {
            spans.push(Span::styled(&text[at..start], ink(TEXT)));
        }
        let style = match hint.style_kind {
            Token::Comment => ink(DIM).add_modifier(Modifier::ITALIC),
            Token::Keyword => strong(),
            Token::Literal => ink(SUCCESS),
            Token::Number => ink(ACCENT),
            Token::Symbol => ink(PRIMARY),
        };
        spans.push(Span::styled(&text[start..end], style));
        at = end;
    }
    if at < range.end {
        spans.push(Span::styled(&text[at..range.end], ink(TEXT)));
    }
    spans
}

impl Browser {
    pub(super) fn render_source(&mut self, f: &mut Frame, pane: Rect) {
        let items = self.github.reader().items();
        let focus = self.github.reader().index();
        let width = pane.width as usize - 8;
        let height = pane.height as usize;
        let text = |id: usize| &items[id].text[6..];
        let rows = wraps(text(focus), width).len();
        let mut top = focus;
        let mut room = (height / 3).min(height.saturating_sub(rows));
        while top > 0 && room > 0 {
            let n = wraps(text(top - 1), width).len();
            if n > room {
                break;
            }
            top -= 1;
            room -= n;
        }
        self.scroll = self.scroll.min(rows.saturating_sub(height) as u16);
        let mut y = 0;
        for i in top..items.len() {
            let current = i == focus;
            let marked = self
                .anchor
                .is_some_and(|a| (a.min(focus)..=a.max(focus)).contains(&i));
            let skip = if current { self.scroll as usize } else { 0 };
            for (part, range) in wraps(text(i), width).into_iter().enumerate().skip(skip) {
                let r = row(pane, y);
                if current {
                    fill(f, r, SCROLL_TRACK);
                } else if marked {
                    fill(f, r, SURFACE_STRONG);
                }
                let gutter = if part == 0 {
                    format!("{:>5} │ ", i + 1)
                } else {
                    "      ╎ ".into()
                };
                let mut spans = vec![Span::styled(
                    gutter,
                    if current || marked {
                        strong()
                    } else {
                        ink(DIM)
                    },
                )];
                spans.extend(content(text(i), range, self.github.highlights(i)));
                f.render_widget(Line::from(spans), r);
                self.hits.push((r, Hit::Row(i)));
                y += 1;
                if y == pane.height {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn color_ranges_survive_wrapping_unicode_and_indentation() {
        let text = "   let café = \"日本語\";   ";
        for width in 4..40 {
            let mut joined = String::new();
            for range in wraps(text, width) {
                let parts = content(
                    text,
                    range,
                    &[Highlight {
                        bytes: 3..6,
                        style_kind: Token::Keyword,
                    }],
                );
                for span in parts {
                    joined.push_str(&span.content);
                }
            }
            assert_eq!(joined, text);
        }
    }
}
