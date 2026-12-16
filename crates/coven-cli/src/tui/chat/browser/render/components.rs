//! The same list/detail renderer serves local drafts and session evidence.
//! Only the surrounding view can dispatch an action.
use super::*;
use crate::tui::chat::highlight::{highlight_line, tokenizer_for, Lang, TokenizerState};

pub(in crate::tui::chat::browser) struct ComponentLayout {
    row: Row,
    width: u16,
    expanded: bool,
    hunk: usize,
    lines: usize,
    paragraph: Paragraph<'static>,
}

fn table(text: &str, width: usize) -> Vec<Line<'static>> {
    let rows: Vec<Vec<_>> = text
        .lines()
        .map(|l| l.split('|').map(str::trim).collect())
        .collect();
    let Some(head) = rows.first() else {
        return vec![];
    };
    let column = width / head.len();
    let mut lines = vec![];
    let stacked = column < 12 || rows.iter().flatten().any(|c| c.width() + 2 > column);
    for (n, cells) in rows.iter().enumerate() {
        if stacked {
            if n == 0 {
                continue;
            }
            for (name, value) in head.iter().zip(cells) {
                lines.push(Line::from(vec![
                    Span::styled(format!("{name}  "), ink(DIM)),
                    Span::styled(value.to_string(), ink(TEXT)),
                ]));
            }
            lines.push(Line::default());
        } else {
            let style = if n == 0 { strong() } else { ink(TEXT) };
            lines.push(Line::from(
                cells
                    .iter()
                    .map(|s| {
                        let mut text = project::short(s, column - 2);
                        text.push_str(&" ".repeat(column.saturating_sub(text.width())));
                        Span::styled(text, style)
                    })
                    .collect::<Vec<_>>(),
            ));
        }
    }
    lines
}

fn body_lines(item: &Row, expanded: bool, width: usize, hunk: usize) -> Vec<Line<'static>> {
    let detail = &item.detail;
    match item.kind {
        Kind::Table => table(detail, width),
        Kind::Group if !expanded => vec![Line::styled("Enter to expand", ink(DIM))],
        Kind::Link => vec![Line::styled("Enter to jump within this page", ink(DIM))],
        Kind::Code | Kind::Diff => {
            let mut state = TokenizerState::default();
            let lang = if item.kind == Kind::Diff {
                Some(Lang::Diff)
            } else {
                tokenizer_for(item.label.rsplit('.').next().unwrap_or_default())
            };
            let mut at = 0;
            detail
                .lines()
                .filter_map(|s| {
                    if s.starts_with("@@") {
                        at += 1;
                    }
                    if hunk != 0 && hunk != at {
                        return None;
                    }
                    Some(match lang {
                        Some(l) => Line::from(highlight_line(s, l, ink(TEXT), &mut state)),
                        None => Line::styled(s.to_string(), ink(TEXT)),
                    })
                })
                .collect()
        }
        Kind::Chart => {
            let bars = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
            let points: String = detail
                .split_whitespace()
                .filter_map(|s| s.parse::<usize>().ok())
                .map(|n| bars[n.min(100) * 7 / 100])
                .collect();
            vec![
                Line::styled(points, strong()),
                Line::styled(detail.clone(), ink(DIM)),
            ]
        }
        Kind::Tree => detail
            .lines()
            .map(|s| Line::styled(format!("  ├  {s}"), ink(TEXT)))
            .collect(),
        Kind::Source | Kind::Event | Kind::Card => detail
            .lines()
            .map(|s| Line::styled(s.to_string(), ink(TEXT)))
            .collect(),
        _ => detail
            .lines()
            .map(|s| {
                if s.is_empty() {
                    return Line::default();
                }
                if let Some(title) = s.strip_prefix("## ") {
                    return Line::styled(title.to_string(), strong());
                }
                Line::from(
                    s.split('`')
                        .enumerate()
                        .map(|(i, t)| {
                            Span::styled(
                                t.to_string(),
                                if i % 2 == 1 { ink(ACCENT) } else { ink(TEXT) },
                            )
                        })
                        .collect::<Vec<_>>(),
                )
            })
            .collect(),
    }
}

fn prefix(kind: Kind, flag: bool) -> String {
    match kind {
        Kind::Task if flag => "[x]",
        Kind::Task => "[ ]",
        Kind::Group if flag => " ▾ ",
        Kind::Group => " ▸ ",
        Kind::Percent(n) => {
            return format!(
                "{n:>3}% {}{}",
                "█".repeat(n as usize / 10),
                "░".repeat(10 - n as usize / 10)
            )
        }
        Kind::Heading => " ◆ ",
        Kind::Tree => " ⌘ ",
        Kind::Link => " ↗ ",
        Kind::Code => " ‹›",
        Kind::Diff => " ± ",
        Kind::Chart => " ▥ ",
        Kind::Table => " ▦ ",
        Kind::Card => " ◇ ",
        Kind::Event => " │ ",
        Kind::Source => " ¶ ",
        Kind::Note => " • ",
    }
    .to_owned()
}

impl Browser {
    pub(super) fn components(&mut self, f: &mut Frame, area: Rect, subtitle: &str) {
        let area = area.inner(Margin::new(area.width.saturating_sub(174) / 2, 0));
        let (list, detail) = if self.focus_detail {
            (Rect::default(), area)
        } else if area.width >= 84 {
            let [a, b] = Layout::horizontal([
                Constraint::Length((area.width * 2 / 5).clamp(32, 58)),
                Constraint::Min(1),
            ])
            .areas(area);
            (a, b)
        } else {
            let [a, b] = Layout::vertical([
                Constraint::Length((area.height / 2).max(2)),
                Constraint::Min(1),
            ])
            .areas(area);
            (a, b)
        };
        let (rows, flags) = if let Some(d) = self
            .state
            .generated
            .as_ref()
            .filter(|_| self.tab() == Tab::Page)
        {
            (&d.page.rows[..], &d.checked[..])
        } else if self.live_tab() {
            let section = self.tab().index() - 1;
            (
                self.panel
                    .data
                    .as_ref()
                    .map_or(&[][..], |r| &r.pages[section][..]),
                &[][..],
            )
        } else {
            (&self.sessions[..], &[][..])
        };
        let i = self.state.pos.index;
        let Some(selected_row) = rows.get(i) else {
            return;
        };
        let flag = |id: usize| flags.get(id).copied().unwrap_or(false);
        if !self.focus_detail {
            fill(f, list, SURFACE_STRONG);
            line(f, row(list, 0), format!(" {subtitle}"), ink(DIM));
            let stride = if list.height as usize > rows.len() * 2 && list.height >= 13 {
                2
            } else {
                1
            };
            let room = (list.height.saturating_sub(1) as usize).div_ceil(stride);
            let start = i
                .saturating_sub(room / 2)
                .min(rows.len().saturating_sub(room));
            for (offset, (index, item)) in
                rows.iter().enumerate().skip(start).take(room).enumerate()
            {
                let r = row(list, (offset * stride + 1) as u16);
                let mark = if i == index { "›" } else { " " };
                let style = if i == index {
                    selected()
                } else if item.kind == Kind::Heading {
                    strong()
                } else if item.kind == Kind::Task && flag(index) {
                    ink(SUCCESS)
                } else {
                    ink(TEXT)
                };
                let label = format!("{mark} {}  {}", prefix(item.kind, flag(index)), item.label);
                line(
                    f,
                    r,
                    project::short(&label, r.width.saturating_sub(1) as usize),
                    style,
                );
                self.hits.push((r, Hit::Row(index)));
            }
        }
        let pane = detail.inner(Margin::new(if detail.width >= 60 { 3 } else { 1 }, 0));
        let count = selected_row
            .detail
            .lines()
            .filter(|l| l.starts_with("@@"))
            .count();
        let suffix = if selected_row.kind == Kind::Diff && count > 0 {
            if self.hunk > 0 {
                format!("   ·   hunk {} / {count}", self.hunk)
            } else if count == 1 {
                "   ·   1 hunk".into()
            } else {
                format!("   ·   {count} hunks")
            }
        } else {
            String::new()
        };
        let header = row(pane, 0);
        line(
            f,
            header,
            project::short(
                &format!("{}{suffix}", selected_row.label),
                pane.width as usize,
            ),
            strong(),
        );
        self.hits.push((header, Hit::Key(K::Enter)));
        let body = Rect::new(
            pane.x,
            pane.y + 1,
            pane.width,
            pane.height.saturating_sub(1),
        );
        self.detail_area = Some(body);
        let expanded = flag(i);
        // The cache holds only one selection. Compare actual bytes too, so a
        // refresh or a revision reusing an ID cannot display earlier evidence.
        if self.component_layout.as_ref().is_none_or(|c| {
            c.width != body.width
                || c.hunk != self.hunk
                || c.expanded != expanded
                || c.row != *selected_row
        }) {
            let lines = body_lines(selected_row, expanded, body.width as usize, self.hunk);
            let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
            self.component_layout = Some(ComponentLayout {
                row: selected_row.clone(),
                width: body.width,
                hunk: self.hunk,
                expanded,
                lines: paragraph.line_count(body.width),
                paragraph,
            });
        }
        let cache = self.component_layout.as_ref().unwrap();
        let max = cache.lines.saturating_sub(body.height as usize) as u16;
        self.scroll = self.scroll.min(max);
        if self.scroll == 0 {
            f.render_widget(&cache.paragraph, body);
        } else {
            f.render_widget(cache.paragraph.clone().scroll((self.scroll, 0)), body);
        }
        if max > 0 {
            line(
                f,
                Rect::new(body.right() - 1, body.bottom() - 1, 1, 1),
                if self.scroll == max { "‹" } else { "›" },
                strong(),
            );
        }
    }
}
