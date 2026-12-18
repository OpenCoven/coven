use super::*;

pub(super) struct Grid {
    headers: Vec<String>,
    align: Vec<Alignment>,
    natural: Vec<usize>,
}

fn cells(s: &str) -> Vec<String> {
    let trimmed = s.trim();
    let mut row = vec![];
    let mut cell = String::new();
    let mut chars = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .chars()
        .peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cell.push('|');
            }
            '|' => {
                row.push(cell.trim().to_owned());
                cell.clear();
            }
            _ => cell.push(c),
        }
    }
    if !cell.is_empty() || !trimmed.ends_with('|') {
        row.push(cell.trim().to_owned());
    }
    row
}

impl Grid {
    pub(super) fn parse(lines: &[impl AsRef<str>]) -> Option<(Self, usize)> {
        let head = lines.first()?.as_ref();
        let rule = lines.get(1)?.as_ref();
        if !head.contains('|') || !rule.contains('|') || !rule.contains('-') {
            return None;
        }
        let headers = cells(head);
        let rules = cells(rule);
        if headers.is_empty() || headers.len() != rules.len() || headers.len() > 64 {
            return None;
        }
        let mut align = vec![];
        for col in rules {
            let fill = col.strip_prefix(':').unwrap_or(&col);
            let fill = fill.strip_suffix(':').unwrap_or(fill);
            if fill.is_empty() || !fill.bytes().all(|b| b == b'-') {
                return None;
            }
            align.push(match (col.starts_with(':'), col.ends_with(':')) {
                (true, true) => Alignment::Center,
                (_, true) => Alignment::Right,
                _ => Alignment::Left,
            });
        }
        let mut natural = vec![1; headers.len()];
        let mut measure = |row: &[String]| {
            for (w, c) in natural.iter_mut().zip(row) {
                *w = (*w).max(markdown_text(c).width());
            }
        };
        measure(&headers);
        let mut n = 2;
        for raw in &lines[2..] {
            let raw = raw.as_ref();
            if !raw.contains('|') || fence(raw).is_some() {
                break;
            }
            let row = cells(raw);
            if row.len() > headers.len() {
                break;
            }
            measure(&row);
            n += 1;
        }
        Some((
            Self {
                headers,
                align,
                natural,
            },
            n,
        ))
    }

    // Fit short fields first, sharing the remaining cells between long ones.
    fn widths(&self, width: usize) -> Option<Vec<usize>> {
        let n = self.headers.len();
        let mut free = width.checked_sub(3 * (n - 1))?;
        let mut order = (0..n).collect::<Vec<_>>();
        order.sort_by_key(|&i| self.natural[i]);
        let mut widths = vec![0; n];
        for (filled, i) in order.into_iter().enumerate() {
            let cap = free / (n - filled);
            if cap < self.natural[i].clamp(2, 14) {
                return None;
            }
            let w = if filled + 1 == n {
                free
            } else {
                self.natural[i].max(2).min(cap)
            };
            widths[i] = w;
            free -= w;
        }
        Some(widths)
    }

    pub(super) fn render(
        &self,
        index: usize,
        raw: &str,
        width: usize,
        copies: &mut Snippets,
    ) -> Vec<Line<'static>> {
        // Choose the band by source row, before wrapping or scrolling. Applying
        // it to the line also paints the unused cells of a stacked record.
        let ground = match index {
            0 => theme::reader::table_heading(),
            1 => bg(),
            n if n.is_multiple_of(2) => theme::reader::table_stripe(),
            _ => bg(),
        };
        let mut rows = self.content(index, raw, width, copies);
        for row in &mut rows {
            row.style = row.style.bg(ground);
            for span in &mut row.spans {
                // Inline code keeps its weight and ink, without cutting holes
                // in a band or obscuring the highlighted heading.
                span.style.bg = None;
            }
        }
        rows
    }

    fn content(
        &self,
        index: usize,
        raw: &str,
        width: usize,
        copies: &mut Snippets,
    ) -> Vec<Line<'static>> {
        let Some(widths) = self.widths(width) else {
            if index == 0 {
                return wrap(
                    inline(&self.headers.join("  ·  "), style(lav()).bold(), copies),
                    width,
                    true,
                );
            }
            if index == 1 {
                return vec![Line::styled("─".repeat(width), style(edge()))];
            }
            let mut rows = vec![];
            for (key, val) in self.headers.iter().zip(cells(raw)) {
                if !val.is_empty() {
                    // Avoid amplifying very long untrusted header text for every row.
                    let label = headline(key, (width / 2).max(8));
                    let mut line = inline(&label, style(lav()).bold(), &mut vec![]);
                    line.push_span(Span::styled("  ", style(faint())));
                    line.spans.extend(inline(&val, style(fg()), copies).spans);
                    rows.extend(wrap(line, width, true));
                }
            }
            if rows.is_empty() {
                rows.push(Line::default());
            }
            return rows;
        };
        if index == 1 {
            let rule = widths
                .iter()
                .map(|&w| "─".repeat(w))
                .collect::<Vec<_>>()
                .join("─┼─");
            return vec![Line::styled(rule, style(edge()))];
        }
        let ink = if index == 0 {
            style(ring()).bold()
        } else {
            style(fg())
        };
        let values = cells(raw);
        let columns = widths
            .iter()
            .enumerate()
            .map(|(i, &w)| {
                let value = values.get(i).map_or("", String::as_str);
                wrap(inline(value, ink, copies), w, true)
            })
            .collect::<Vec<_>>();
        let height = columns.iter().map(Vec::len).max().unwrap_or(1);
        (0..height)
            .map(|j| {
                let mut line = Line::default();
                for (i, (&w, col)) in widths.iter().zip(&columns).enumerate() {
                    if i > 0 {
                        line.push_span(Span::styled(" │ ", style(faint())));
                    }
                    let cell = col.get(j);
                    let free = w.saturating_sub(cell.map_or(0, Line::width));
                    let left = match self.align[i] {
                        Alignment::Left => 0,
                        Alignment::Center => free / 2,
                        Alignment::Right => free,
                    };
                    line.push_span(" ".repeat(left));
                    if let Some(v) = cell {
                        line.spans.extend(v.spans.iter().cloned());
                    }
                    line.push_span(" ".repeat(free - left));
                }
                line
            })
            .collect()
    }
}
