//! The same list/detail renderer serves local drafts and session evidence.
//! Only the surrounding view can dispatch an action.
use super::*;
use crate::tui::chat::highlight::{highlight_line, tokenizer_for, TokenizerState};

pub(in crate::tui::chat::browser) struct ComponentLayout {
    row: Row,
    width: u16,
    expanded: bool,
    hunk: usize,
    lines: usize,
    paragraph: Paragraph<'static>,
    patch: Option<codiff::Excerpt>,
    scroll: u16,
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

fn body_lines(item: &Row, expanded: bool, width: usize) -> Vec<Line<'static>> {
    let detail = &item.detail;
    match item.kind {
        Kind::Table => table(detail, width),
        Kind::Group if !expanded => vec![Line::styled("Enter to expand", ink(DIM))],
        Kind::Link => vec![Line::styled("Enter to jump within this page", ink(DIM))],
        Kind::Diff => unreachable!("patches have a separate cell layout"),
        Kind::Code => {
            let mut state = TokenizerState::default();
            let lang = tokenizer_for(item.label.rsplit('.').next().unwrap_or_default());
            detail
                .lines()
                .map(|s| match lang {
                    Some(l) => Line::from(highlight_line(s, l, ink(TEXT), &mut state)),
                    None => Line::styled(s.to_string(), ink(TEXT)),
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
        Kind::Tree => {
            let mut paths = detail.lines().peekable();
            let mut lines = Vec::new();
            while let Some(path) = paths.next() {
                let branch = if paths.peek().is_some() { "├" } else { "╰" };
                lines.push(Line::from(vec![
                    Span::styled(format!(" {branch}  "), ink(DIM)),
                    Span::styled(path.to_owned(), ink(TEXT)),
                ]));
            }
            lines
        }
        Kind::Source | Kind::Event | Kind::Card => detail
            .lines()
            .map(|s| {
                let metadata = item.kind == Kind::Event
                    && (s.starts_with("Event #")
                        || s.starts_with("Events #")
                        || s.starts_with("Command #")
                        || s.starts_with("Result #")
                        || s.as_bytes().get(10) == Some(&b'T') && s.ends_with('Z'));
                Line::styled(s.to_string(), ink(if metadata { DIM } else { TEXT }))
            })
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

fn review_label(tab: Tab, item: &Row) -> String {
    let id = item.id.as_str();
    if tab == Tab::Changes && item.kind == Kind::Diff {
        if let Some((_, path)) = id.split_once("/diff/") {
            let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
            let status = item.label.rsplit_once(" · ").map_or("", |(_, s)| s);
            return [file, status, dir]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
        }
    }
    let glyph = match id {
        "request" => "↑",
        "reply" | "reported-reply" => "↓",
        "reported-denial" | "missing" | "partial-edits" | "partial-runs" | "window" => "!",
        "activity" => "≋",
        "evidence" | "context" => "◇",
        "terminal" => "■",
        "changes" | "reports" => "±",
        "commands" => "›",
        _ => "·",
    };
    format!("{glyph}  {}", item.label)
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
        let live = self.live_tab();
        let (list, detail) = if self.focus_detail {
            (Rect::default(), area)
        } else if area.width >= 84 {
            let [a, b] = Layout::horizontal([
                Constraint::Length((area.width.saturating_mul(2) / 5).clamp(32, 58)),
                Constraint::Min(1),
            ])
            .areas(area);
            let gap = if live { 2 } else { 0 };
            (Rect::new(a.x, a.y, a.width - gap, a.height), b)
        } else {
            let [a, b] = Layout::vertical([
                Constraint::Length((area.height / 2).max(2)),
                Constraint::Min(1),
            ])
            .areas(area);
            (a, b)
        };
        let list = if live && list.height >= 10 && list.width >= 28 && detail.height >= 6 {
            collections::review_card(f, list);
            self.windows.push((list, color(SURFACE)));
            list.inner(Margin::new(1, if detail.height >= 12 { 2 } else { 1 }))
        } else {
            list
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
            return;
        };
        let i = self.state.pos.index;
        let Some(selected_row) = rows.get(i) else {
            return;
        };
        let flag = |id: usize| flags.get(id).copied().unwrap_or(false);
        if !self.focus_detail {
            if !live {
                fill(f, list, SURFACE_STRONG);
            }
            let indicator = format!("{} / {} ", i + 1, rows.len());
            let heading = row(list, 0);
            line(
                f,
                heading,
                format!(" {subtitle}"),
                if live {
                    ink(TEXT).add_modifier(Modifier::BOLD)
                } else {
                    ink(DIM)
                },
            );
            if subtitle.width() + indicator.len() + 2 < list.width as usize {
                let n = indicator.len() as u16;
                line(
                    f,
                    Rect::new(heading.right() - n, heading.y, n, 1),
                    indicator,
                    ink(ACCENT),
                );
            }
            let stride = if live && list.height as usize >= rows.len() * 3 + 2 {
                3
            } else if list.height as usize > rows.len() * 2 && list.height >= 13 {
                2
            } else {
                1
            };
            let start_y = if live && list.height >= 9 { 2 } else { 1 };
            let room = (list.height.saturating_sub(start_y) as usize).div_ceil(stride);
            let start = i
                .saturating_sub(room / 2)
                .min(rows.len().saturating_sub(room));
            for (offset, (index, item)) in
                rows.iter().enumerate().skip(start).take(room).enumerate()
            {
                let mut r = row(list, (offset * stride) as u16 + start_y);
                let mut hit = r;
                if stride == 3 {
                    hit.height = 3;
                    r.y += 1;
                    if i == index {
                        Self::selection_card(&mut self.windows, f, hit);
                    }
                }
                let mark = if live && i == index {
                    ""
                } else if i == index {
                    "›"
                } else {
                    " "
                };
                let report = self.live_tab()
                    && matches!(self.tab(), Tab::Overview | Tab::Evidence)
                    && item.id.starts_with("run-");
                let alert = report
                    && self.panel.data.as_ref().is_some_and(|r| {
                        r.runs
                            .iter()
                            .any(|run| run.id() == item.id && run.needs_attention())
                    });
                let style = if i == index && live {
                    if stride != 3 {
                        collections::review_selection(f, r);
                    }
                    ink(TEXT).add_modifier(Modifier::BOLD)
                } else if i == index {
                    selected()
                } else if alert {
                    ink(DANGER)
                } else if item.kind == Kind::Heading {
                    strong()
                } else if item.kind == Kind::Task && flag(index) {
                    ink(SUCCESS)
                } else {
                    ink(TEXT)
                };
                let icon = if alert {
                    " ! ".into()
                } else if report {
                    " ›_".into()
                } else {
                    prefix(item.kind, flag(index))
                };
                let label = if live && !alert && !report {
                    format!("{mark} {}", review_label(self.tab(), item))
                } else {
                    format!("{mark} {icon}  {}", item.label)
                };
                let r_text = if live && i == index {
                    Rect::new(r.x + 1, r.y, r.width - 1 - u16::from(stride == 3), 1)
                } else {
                    r
                };
                line(
                    f,
                    r_text,
                    project::short(&label, r_text.width.saturating_sub(1) as usize),
                    style,
                );
                self.hits.push((hit, Hit::Row(index)));
            }
        }
        let pane = if self.focus_detail {
            detail
        } else if live && detail.height >= 6 {
            collections::review_card(f, detail);
            self.windows.push((detail, color(SURFACE)));
            detail.inner(Margin::new(
                if detail.width >= 60 { 3 } else { 2 },
                if detail.height >= 12 { 2 } else { 1 },
            ))
        } else if live {
            fill(f, detail, SURFACE_STRONG);
            detail.inner(Margin::new(1, 0))
        } else {
            detail.inner(Margin::new(if detail.width >= 60 { 3 } else { 1 }, 0))
        };
        let mut count = 0;
        let mut added = 0;
        let mut removed = 0;
        if selected_row.kind == Kind::Diff {
            for line in selected_row.detail.lines() {
                if line.starts_with("@@") {
                    count += 1;
                } else if count > 0 && line.starts_with('+') {
                    added += 1;
                } else if count > 0 && line.starts_with('-') {
                    removed += 1;
                }
            }
        }
        let suffix = if count > 0 && (pane.width >= 48 || self.hunk > 0) {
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
        // In a stacked layout the selected row already labels the detail.
        let stacked = live && !self.focus_detail && area.width < 84 && count == 0;
        let skip = if stacked {
            0
        } else {
            let header = row(pane, 0);
            let stats = if live && count > 0 {
                format!("+{added} −{removed}  ")
            } else {
                String::new()
            };
            let title = project::short(
                &format!("{stats}{}{suffix}", selected_row.label),
                pane.width as usize,
            );
            // Leave the dim engraving in its own palette. Styling the entire
            // header would turn its dots into a bright stripe.
            f.buffer_mut()
                .set_stringn(header.x, header.y, title, header.width as usize, strong());
            self.hits.push((header, Hit::Key(K::Enter)));
            if live && pane.height >= 8 {
                2
            } else {
                1
            }
        };
        let body = Rect::new(
            pane.x,
            pane.y + skip,
            pane.width,
            pane.height.saturating_sub(skip),
        );
        if body.is_empty() {
            return;
        }
        self.detail_area = Some(body);
        let expanded = flag(i);
        // Keep a short history of small diffs. Highlighting and measuring
        // every hunk on every Up/Down key is expensive. Match actual content
        // too: an ID can survive a refresh or a revision. Keep large or
        // non-diff rows only as the current selection.
        let split = live && codiff::split(body.width, self.patch_split);
        let history = &mut self.component_layout;
        let opening_patch = live
            && selected_row.kind == Kind::Diff
            && history.front().is_none_or(|c| {
                c.row != *selected_row
                    || c.hunk != self.hunk
                    || c.width != body.width
                    || c.patch.as_ref().is_some_and(|p| p.split != split)
            });
        let entry = if let Some(i) = history.iter().position(|c| {
            c.width == body.width
                && c.hunk == self.hunk
                && c.patch.as_ref().is_none_or(|p| p.split == split)
                && c.expanded == expanded
                && c.row == *selected_row
        }) {
            history.remove(i).unwrap()
        } else {
            let (patch, paragraph, lines) = if selected_row.kind == Kind::Diff {
                let patch = codiff::excerpt(
                    &selected_row.label,
                    &selected_row.detail,
                    self.hunk,
                    body.width,
                    split,
                );
                let lines = patch.len();
                (Some(patch), Paragraph::default(), lines)
            } else {
                let lines = body_lines(selected_row, expanded, body.width as usize);
                let paragraph = Paragraph::new(lines).wrap(Wrap { trim: false });
                let lines = paragraph.line_count(body.width);
                (None, paragraph, lines)
            };
            ComponentLayout {
                row: selected_row.clone(),
                width: body.width,
                hunk: self.hunk,
                expanded,
                lines,
                patch,
                paragraph,
                scroll: 0,
            }
        };
        if history
            .front()
            .is_some_and(|c| c.row.kind != Kind::Diff || c.row.detail.len() > 8192 || c.lines > 512)
        {
            history.pop_front();
        }
        history.truncate(9);
        history.push_front(entry);
        let cache = history.front_mut().unwrap();
        let max = cache
            .lines
            .saturating_sub(body.height as usize)
            .min(u16::MAX as usize) as u16;
        if opening_patch && self.scroll == 0 && body.height < 12 {
            if let Some(patch) = &cache.patch {
                self.scroll = patch.initial_scroll(body.height);
            }
        }
        self.scroll = self.scroll.min(max);
        if let Some(patch) = &cache.patch {
            patch.draw(f, body, self.scroll, &mut self.patch_map);
            return;
        }
        if self.scroll != cache.scroll {
            cache.paragraph = std::mem::take(&mut cache.paragraph).scroll((self.scroll, 0));
            cache.scroll = self.scroll;
        }
        f.render_widget(&cache.paragraph, body);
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
