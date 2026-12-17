use super::*;
use crate::tui::chat::highlight::{highlight_line, tokenizer_for, TokenizerState};

impl Browser {
    pub(super) fn local_source(&mut self, f: &mut Frame, area: Rect) {
        let Some(source) = self.checkout.source.as_ref() else {
            return;
        };
        let area = area.inner(Margin::new((area.width.saturating_sub(164) / 2).max(1), 0));
        let [title, meta, body, footer, actions] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        line(
            f,
            title,
            format!(" ✦  Local source   /   {}", source.path),
            strong(),
        );
        line(
            f,
            meta,
            format!(" {}   ·   {}", source.comparison, "read only"),
            ink(if source.matches { SUCCESS } else { ACCENT }),
        );
        let room = body.height as usize;
        let top = source
            .cursor
            .saturating_sub(room / 3)
            .min(source.lines.len().saturating_sub(room));
        let mut state = TokenizerState::default();
        let lang = tokenizer_for(source.path.rsplit('.').next().unwrap_or(""));
        self.detail_area = Some(body);
        for (i, s) in source.lines.iter().enumerate().skip(top).take(room) {
            let area = row(body, (i - top) as u16);
            let active = i == source.cursor;
            if active {
                fill(f, area, SCROLL_TRACK);
            }
            let mut spans = vec![Span::styled(
                format!("{}{:>5}  ", if active { "›" } else { " " }, i + 1),
                if active { strong() } else { ink(DIM) },
            )];
            let text = s
                .chars()
                .skip(source.horizontal)
                .take(body.width as usize)
                .collect::<String>();
            if let Some(l) = lang {
                spans.extend(highlight_line(&text, l, ink(TEXT), &mut state));
            } else {
                spans.push(Span::styled(text, ink(TEXT)));
            }
            f.render_widget(Line::from(spans), area);
            self.hits.push((area, Hit::SourceLine(i)));
        }
        if source.lines.is_empty() {
            line(f, body, "Empty file", ink(DIM));
        }
        line(
            f,
            footer,
            format!(
                " Line {} / {}   ·   column {}   ·   captured locally",
                (source.cursor + 1).min(source.lines.len()),
                source.lines.len(),
                source.horizontal + 1
            ),
            ink(DIM),
        );
        self.buttons(
            f,
            actions,
            if source.targets.is_empty() {
                &[
                    ('s', "S Back"),
                    ('f', "F Draft"),
                    ('k', "K Up"),
                    ('j', "J Down"),
                ]
            } else {
                &[
                    ('s', "S Diff"),
                    ('f', "F Draft"),
                    ('[', "[ Prev"),
                    (']', "] Next"),
                    ('k', "K Up"),
                    ('j', "J Down"),
                ]
            },
            None,
        );
    }
}
