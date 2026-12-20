//! Cell-aware wrapping shared by the Markdown and patch readers.
use ratatui::{
    style::Style,
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

pub(super) fn wrap(line: Line<'static>, width: usize, words: bool) -> Vec<Line<'static>> {
    if line.width() <= width {
        return vec![line];
    }
    let mut lines = vec![];
    let mut current = Line::default();
    let mut used = 0;
    let mut word = Vec::new();
    let mut size = 0;
    let mut symbols = line.styled_graphemes(Style::default()).peekable();
    while let Some(g) = symbols.next() {
        size += g.symbol.width();
        let end = !words || g.symbol == " " || size >= width || symbols.peek().is_none();
        word.push(g);
        if end {
            if used > 0 && used + size > width {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            for g in word.drain(..) {
                let n = g.symbol.width();
                if used + n > width && used > 0 {
                    lines.push(std::mem::take(&mut current));
                    used = 0;
                }
                if let Some(last) = current.spans.last_mut().filter(|s| s.style == g.style) {
                    last.content.to_mut().push_str(g.symbol);
                } else {
                    current.push_span(Span::styled(g.symbol.to_owned(), g.style));
                }
                used += n;
            }
            size = 0;
        }
    }
    lines.push(current);
    lines
}
