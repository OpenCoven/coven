mod checkout;
mod components;
mod document;
mod palette;
mod project;
pub(super) use project::short;
mod review;
mod shelf;
mod source;
use super::*;
use crate::theme::{
    ratatui_color as color, ratatui_style as ink, BORDER_DIM, DANGER, PRIMARY,
    PRIMARY_STRONG as ACCENT, SCROLL_TRACK, SUCCESS, SURFACE, SURFACE_STRONG, TEXT,
    TEXT_DIM as DIM,
};
use crate::tui::chat::ambient::Surface;
pub(super) use components::ComponentLayout;
pub(super) use document::DocumentLayout;
use ratatui::{
    layout::{Constraint, Layout, Margin},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Sparkline, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;

fn strong() -> Style {
    ink(ACCENT).add_modifier(Modifier::BOLD)
}
fn line(f: &mut Frame, rect: Rect, text: impl Into<String>, style: Style) {
    let text = text.into();
    if rect.height == 1 && !text.contains('\n') {
        f.buffer_mut().set_style(rect, style);
        f.buffer_mut()
            .set_stringn(rect.x, rect.y, text, rect.width as usize, style);
    } else {
        f.render_widget(Paragraph::new(text).style(style), rect);
    }
}
fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + offset.min(area.height),
        area.width,
        u16::from(offset < area.height),
    )
}
fn fill(f: &mut Frame, rect: Rect, surface: crate::theme::Rgb) {
    let bg = color(surface);
    if bg != ratatui::style::Color::Reset {
        f.buffer_mut().set_style(rect, Style::default().bg(bg));
    }
}
fn selected() -> Style {
    ink(TEXT)
        .bg(color(SCROLL_TRACK))
        .add_modifier(Modifier::BOLD)
}

impl Browser {
    fn buttons(&mut self, f: &mut Frame, area: Rect, items: &[(char, &str)], active: Option<char>) {
        let mut x = area.x;
        for &(key, text) in items {
            let width = text.width() as u16 + 2;
            if x + width > area.right() {
                break;
            }
            let r = Rect::new(x, area.y, width, 1);
            let style = if active == Some(key) {
                ink(SURFACE)
                    .bg(color(PRIMARY))
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                ink(DIM)
            };
            line(f, r, format!(" {text} "), style);
            self.hits.push((
                r,
                Hit::Key(if key == '\n' { K::Enter } else { K::Char(key) }),
            ));
            x += width + 1;
        }
    }

    fn input_field(&self, f: &mut Frame, area: Rect, prefix: &str) {
        let mut tail = self.input.as_str();
        let mut width = prefix.width() + tail.width();
        while !tail.is_empty() && width >= area.width as usize {
            let ch = tail.chars().next().unwrap();
            tail = &tail[ch.len_utf8()..];
            width = prefix.width() + tail.width();
        }
        line(
            f,
            area,
            format!("{prefix}{tail}"),
            if self.mode == Some(Mode::Project) {
                ink(TEXT).bg(Surface::Card.color())
            } else {
                strong().bg(color(SCROLL_TRACK))
            },
        );
        f.set_cursor_position((area.x + width.min(area.width as usize - 1) as u16, area.y));
    }

    pub(in crate::tui::chat) fn render(&mut self, f: &mut Frame, active: bool, can_ask: bool) {
        self.hits.clear();
        self.detail_area = None;
        if self.reading_repo() {
            if let Some(reader) = self.repo_reader.as_mut() {
                reader.render(f);
                return;
            }
        }
        let area = f.area();
        let picker = self.tab() == Tab::GitHub
            && self.project_view.library_index.is_none()
            && self.github.current().is_none()
            && !self.github.reader().busy()
            && !self.github.failed();
        if picker
            && area.width >= 12
            && area.height >= 6
            && self.palette.is_none()
            && self.review.is_none()
            && self.checkout.source.is_none()
            && matches!(self.mode, None | Some(Mode::Project))
        {
            self.picker(f, area, active);
            return;
        }
        fill(f, area, SURFACE);
        if area.width < 32 || area.height < 12 {
            line(f, area, "Need 32×12 · Esc chat", strong());
            return;
        }
        if self.in_collections() {
            let phase = self
                .ambient
                .collection_wave(self.collections.animating() && area.height >= 19);
            self.collections.render(f, phase);
            return;
        }
        if self.checkout.source.is_some() {
            self.local_source(f, area, can_ask);
            return;
        }
        if let Some(i) = self.palette {
            self.palette_view(f, area, i);
            return;
        }
        if self.review.is_some() {
            self.review_panel(f, area);
            return;
        }
        let tab = self.tab();
        let wide = area.width >= 100;
        let [top, address, body, actions, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(area);
        let base = color(SURFACE);
        let bar = color(SURFACE_STRONG);
        f.buffer_mut().set_style(top, Style::default().bg(bar));
        f.buffer_mut().set_style(actions, Style::default().bg(bar));
        f.buffer_mut().set_style(status, Style::default().bg(base));
        let title = match tab {
            Tab::Overview if !self.state.pos.sample => "Session review",
            Tab::Page if self.shelf.cursor.is_some() => "Saved pages",
            Tab::Overview => "Release",
            Tab::Activity if self.state.pos.sample => "Checklist",
            _ => tab.name(),
        };
        let back = Rect::new(top.x, top.y, 9, 1);
        let menu = Rect::new(top.right() - 8, top.y, 8, 1);
        let normal = self.mode.is_none() && !self.busy();
        if normal {
            line(f, back, " F2 Chat", ink(PRIMARY));
            self.hits.push((back, Hit::Key(K::F(2))));
            line(f, menu, " . Menu", ink(PRIMARY));
            self.hits.push((menu, Hit::Key(K::Char('.'))));
        }
        f.render_widget(
            Line::styled(title, strong()).centered(),
            Rect::new(back.right(), top.y, top.width - 17, 1),
        );
        let provenance = match tab {
            Tab::GitHub if self.github.url().is_none() => "Public GitHub · read only",
            Tab::GitHub => "Public repository · read only",
            _ if self.following() && self.panel.error.is_some() => "Reconnecting · R Retry",
            _ if self.following() => "● Following this session",
            _ if self.live_tab() && self.panel.newer => "New activity · R Refresh",
            _ if self.live_tab() => "Session record",
            Tab::Overview | Tab::Changes | Tab::Evidence | Tab::Activity => "SAMPLE · run #482",
            Tab::Page if self.shelf.cursor.is_some() => "Saved on this device",
            Tab::Page if self.state.generated.is_none() => "LOCAL",
            Tab::Page if self.state.generated.as_ref().is_some_and(|d| d.imported) => {
                "CHAT · unverified"
            }
            Tab::Page if self.source().is_some_and(|s| s.offline) => "OFFLINE · unverified",
            Tab::Page => "LOCAL · unverified",
            Tab::Docs => "READ ONLY",
            Tab::Sessions => "Choose a conversation to inspect",
            Tab::Help => "CONTROLS",
        };
        let saved = if tab == Tab::Page
            && self.shelf.cursor.is_none()
            && self
                .state
                .generated
                .as_ref()
                .is_some_and(|d| self.shelf.saved(d.id))
        {
            " · Saved copy"
        } else {
            ""
        };
        line(
            f,
            address,
            match tab {
                Tab::GitHub if self.github.current().is_some() => format!(
                    " Read only · {}",
                    project::short(
                        &self.project_url(),
                        address.width.saturating_sub(14) as usize
                    )
                ),
                Tab::Docs if !self.reader.items().is_empty() => {
                    format!(" {}", self.reader.origin())
                }
                _ => format!(" {provenance}{saved}"),
            },
            ink(DIM).bg(base),
        );
        let body = body.inner(Margin::new(
            if wide { 3 } else { 1 },
            u16::from(area.height >= 29),
        ));
        if let Some(i) = self.shelf.cursor {
            self.library_pages(f, body, i);
        } else if self.live_tab() {
            self.session_content(f, body);
        } else if tab == Tab::GitHub {
            self.project(f, body);
        } else if tab == Tab::Docs && !self.reader.items().is_empty() {
            self.document(f, body);
        } else if tab == Tab::Help {
            self.text(f,body,"Quick guide\n\nF2    Return to the conversation\nF3    Browse sessions\n.     Choose a page\n\n↑ ↓   Select a row\nEnter Open the selection\n←     Go back\nEsc   Close\n\nIn a session\nA     Inspect the result\nS     Read the source\nF     Draft a follow-up\nT     Create a checklist\n\nOn GitHub\nEnter Open the reader\n/     Search repositories\n?     Reader keys\nV     HTML explorer");
        } else {
            self.content(f, body)
        }
        if let Some(mode) = self.mode {
            self.input_field(f, actions, &format!(" {} › ", mode.label()));
        } else if self.busy() {
            let task = if self.checkout.pending.is_some() {
                "Reading local source"
            } else if self.panel.busy() {
                "Reading session"
            } else if self.project_view.search.is_some() {
                "Searching GitHub"
            } else if tab == Tab::GitHub {
                "Reading GitHub"
            } else {
                "Reading document"
            };
            line(f, actions, format!(" {task}…   Esc Cancel"), strong());
        } else {
            self.buttons(f, actions, self.primary_actions(can_ask), None);
        }
        let hint = if !self.notice.is_empty() {
            self.notice.as_str()
        } else if self.mode.is_some() {
            "Enter Confirm   Esc Cancel"
        } else if self.focus_detail {
            "↑↓ Scroll   Esc Collapse"
        } else if tab == Tab::GitHub
            && !self.project_view.results.is_empty()
            && self.project_view.library_index.is_none()
        {
            "↑↓ Choose   Esc Back"
        } else if active {
            "Reply in progress · F2 Chat"
        } else if tab == Tab::GitHub && self.github.current().is_some() {
            "← Files   Backspace Parent   G Reader"
        } else if self.live_tab() && tab != Tab::Overview {
            "← Back"
        } else {
            ""
        };
        line(f, status, format!(" {hint}"), ink(DIM));
    }

    // Offer only actions that apply to the current selection. All other
    // destinations are reachable through the menu or direct shortcuts.
    fn primary_actions(&self, can_ask: bool) -> &'static [(char, &'static str)] {
        match self.tab() {
            _ if self.focus_detail => &[('\n', "Enter Collapse")],
            _ if self.live_tab() && self.panel.data.is_none() => {
                &[('r', "R Retry"), ('7', "7 Sessions")]
            }
            Tab::Changes
                if self.live_tab()
                    && self
                        .session_rows()
                        .get(self.state.pos.index)
                        .is_some_and(|r| r.id.contains("/diff/")) =>
            {
                if self.write_receipt().is_some() {
                    &[
                        ('\n', "Enter Expand"),
                        ('s', "S Source"),
                        ('a', "A Receipt"),
                    ]
                } else {
                    &[('\n', "Enter Expand"), ('s', "S Source")]
                }
            }
            Tab::Evidence if self.current_run().is_some_and(|run| run.location.is_some()) => {
                &[('s', "S Source"), ('a', "A Event"), ('c', "C Command")]
            }
            Tab::Evidence if self.current_run().is_some() => {
                &[('a', "A Event"), ('c', "C Command")]
            }
            _ if self.live_tab() && self.panel.newer => &[('r', "R Refresh")],
            _ if self.live_tab() && can_ask => &[('\n', "Enter Inspect"), ('f', "F Ask")],
            _ if self.live_tab() => &[('\n', "Enter Inspect")],
            Tab::GitHub if self.project_view.library_index.is_some() => {
                &[('\n', "Enter Open"), ('b', "B Close")]
            }
            Tab::GitHub if self.github.failed() => &[('t', "T Retry"), ('w', "W Browser")],
            Tab::GitHub if self.github.current().is_none() => {
                &[('\n', "Enter Open"), ('/', "/ Search"), ('b', "B Saved")]
            }
            Tab::GitHub if self.github.directory() => &[('\n', "Enter Open"), ('/', "/ Filter")],
            Tab::GitHub => &[('f', "F Find"), ('w', "W Browser")],
            Tab::Sessions => &[('\n', "Enter Review"), ('r', "R Refresh")],
            Tab::Page if self.shelf.cursor.is_some() => &[('\n', "Enter Open")],
            Tab::Page if self.state.generated.is_none() => &[('l', "L Saved")],
            Tab::Page
                if self
                    .state
                    .generated
                    .as_ref()
                    .is_some_and(|d| d.checklist.is_some()) =>
            {
                &[('a', "A Inspect"), ('s', "S Review"), ('p', "P Save")]
            }
            Tab::Page if self.source().is_some() => &[('s', "S Source"), ('p', "P Save")],
            Tab::Page => &[('p', "P Save"), ('l', "L Saved")],
            Tab::Docs if self.reader.items().is_empty() => {
                &[('d', "D Coven docs"), ('o', "O Open")]
            }
            Tab::Docs => &[
                ('\n', "Enter Follow"),
                ('f', "F Find"),
                ('l', "L Next link"),
            ],
            Tab::Help => &[('.', ". Menu")],
            _ => &[('\n', "Enter Inspect"), ('9', "9 Leave sample")],
        }
    }
    fn text(&mut self, f: &mut Frame, area: Rect, text: &str) {
        let p = Paragraph::new(text)
            .style(ink(TEXT))
            .wrap(Wrap { trim: false });
        let max = p
            .line_count(area.width)
            .saturating_sub(area.height as usize) as u16;
        self.scroll = self.scroll.min(max);
        f.render_widget(p.scroll((self.scroll, 0)), area);
        if max > 0 {
            line(
                f,
                Rect::new(area.right() - 1, area.bottom() - 1, 1, 1),
                if self.scroll == max { "‹" } else { "›" },
                strong(),
            );
        }
    }
    fn session_content(&mut self, f: &mut Frame, area: Rect) {
        let Some(data) = self.panel.data.as_ref() else {
            line(f, row(area, 0), self.tab().name(), strong());
            let msg = if self.panel.busy() {
                "Reading session records…"
            } else {
                self.panel.error.unwrap_or("F3 Sessions · R retry")
            };
            line(f, row(area, 2), msg, ink(DIM));
            return;
        };
        let section = self.tab().name();
        let title = if self.following() && data.session.status == "running" {
            format!("{}  ·  current conversation", data.session.harness)
        } else {
            format!("{}  ·  {}", data.summary, data.title)
        };
        line(
            f,
            row(area, 0),
            project::short(&title, area.width as usize),
            ink(TEXT).add_modifier(Modifier::BOLD),
        );
        let offset = if area.height >= 12 { 2 } else { 1 };
        let body = Rect::new(area.x, area.y + offset, area.width, area.height - offset);
        self.components(f, body, section);
    }
    fn content(&mut self, f: &mut Frame, body: Rect) {
        let tab = self.tab();
        let i = self.state.pos.index;
        let title = match tab {
            Tab::Overview => "Release review".into(),
            Tab::Changes => "Platform comparison".into(),
            Tab::Activity => format!(
                "Follow-up checklist   {}/{} done",
                self.state
                    .tasks
                    .iter()
                    .filter(|&&j| self.state.checked[j])
                    .count(),
                self.state.tasks.len()
            ),
            Tab::Evidence => "Source logs · Enter adds a task".into(),
            Tab::Page => self
                .state
                .generated
                .as_ref()
                .map_or_else(|| "Saved pages".into(), |d| d.page.title.clone()),
            Tab::Docs => "Document reader".into(),
            Tab::Sessions => "Sessions".into(),
            Tab::GitHub | Tab::Help => return,
        };
        line(
            f,
            row(body, 0),
            title,
            ink(TEXT).add_modifier(Modifier::BOLD),
        );
        let mut offset = if body.height >= 22 { 2 } else { 1 };
        if let Some(source) = self.source().filter(|_| tab == Tab::Page) {
            let path = source.excerpt.url.trim_start_matches("https://github.com/");
            let r = row(body, 1);
            line(
                f,
                r,
                format!(" ↗ {}", project::short(path, body.width as usize - 4)),
                ink(ACCENT),
            );
            self.hits.push((r, Hit::Key(K::Char('s'))));
            offset = if body.height >= 16 { 3 } else { 2 };
        }
        if tab == Tab::Overview && self.state.chart && body.height >= 12 {
            let h = if body.height >= 20 { 6 } else { 3 };
            let r = Rect::new(body.x, body.y + offset, body.width, h);
            let [left, right] = Layout::horizontal([
                Constraint::Length(if body.width < 60 { 15 } else { 24 }),
                Constraint::Min(1),
            ])
            .areas(r);
            line(f, row(left, 0), "6 / 8 passed", ink(SUCCESS));
            line(f, row(left, 1), "2 failed", ink(DANGER));
            f.render_widget(
                Line::from(vec![
                    Span::styled("▰▰▰▰▰▰", ink(SUCCESS)),
                    Span::styled("▰▰", ink(DANGER)),
                ]),
                row(left, 2),
            );
            line(
                f,
                row(right, 0),
                if right.width >= 30 {
                    "Run duration · 32 runs · 6m 42s"
                } else {
                    "Duration · 6m42"
                },
                ink(DIM),
            );
            let plot = Rect::new(right.x, right.y + 1, right.width, h - 1);
            let width = plot.width as usize;
            let values = (0..width)
                .map(|x| {
                    let bucket = ((x + 1) * 32 - 1) / width;
                    if width >= 64 && x + 1 < width && (x + 1) * 32 / width != x * 32 / width {
                        0
                    } else {
                        sample::RUNS[bucket]
                    }
                })
                .collect::<Vec<_>>();
            f.render_widget(
                Sparkline::default()
                    .data(&values)
                    .max(465)
                    .style(ink(ACCENT)),
                plot,
            );
            offset += h + u16::from(body.height >= 20);
        } else if tab == Tab::Changes {
            for os in ["macOS", "Linux", "Windows"] {
                let count = CHECKS.iter().filter(|c| c.os == os).count();
                let pass = CHECKS.iter().filter(|c| c.os == os && c.passed).count();
                let blocks = 12 * pass / count;
                line(
                    f,
                    row(body, offset),
                    format!(
                        "{os:<8} {}{} {pass}/{count}",
                        "█".repeat(blocks),
                        "░".repeat(12 - blocks)
                    ),
                    ink(if pass == count { SUCCESS } else { ACCENT }),
                );
                offset += 1;
            }
        }
        let ids = self.ids();
        let focus = i;
        let subtitle = match tab {
            Tab::Overview | Tab::Changes => format!(
                "{} check{} · {} · {}",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                self.state.pos.os.unwrap_or("All systems"),
                match self.state.pos.filter {
                    Some(true) => "Passed",
                    Some(false) => "Failed",
                    None => "All",
                }
            ),
            Tab::Activity => "Space toggles · sample results stay unchanged".into(),
            Tab::Docs => "Enter follows links · [ ] history".into(),
            Tab::Page
                if self
                    .state
                    .generated
                    .as_ref()
                    .is_some_and(|d| d.origin.is_some()) =>
            {
                "S Review · local notes only".into()
            }
            Tab::Page if self.source().is_some() => {
                let source = self.source().unwrap();
                format!(
                    "S Source · {} · {}",
                    source.purpose.label(),
                    source.excerpt.label
                )
            }
            Tab::Page => "Unverified · Space toggles tasks".into(),
            _ => "↑↓ Select · < > Scroll details".into(),
        };
        let rest = Rect::new(body.x, body.y + offset, body.width, body.height - offset);
        if ids.is_empty() {
            let info = match tab {
                Tab::Page => "Press L to open saved pages.",
                Tab::Sessions => "No session records. R refreshes the snapshot.\nEsc returns to chat.",
                Tab::Docs => "D opens https://docs.opencoven.ai/docs\nEnter opens https://ratatui.rs/\nO opens an approved public document, e.g. https://docs.rs/ratatui/\n\nText and links only. Documents stay out of prompts.",
                _ => "No matching checks. Press A to show all."
            };
            self.text(f, rest, info);
            return;
        }
        if tab == Tab::Page {
            self.components(f, rest, &subtitle);
            return;
        }
        let (list, info) = if body.width >= 98 {
            let [a, b] =
                Layout::horizontal([Constraint::Percentage(56), Constraint::Min(1)]).areas(rest);
            (a, b)
        } else {
            let [a, b] = Layout::vertical([
                Constraint::Min(2),
                Constraint::Length((rest.height / 2).clamp(2, 6)),
            ])
            .areas(rest);
            (a, b)
        };
        line(f, row(list, 0), subtitle, ink(DIM));
        let stride = if list.height >= 17 && ids.len() <= 10 {
            2
        } else {
            1
        };
        let room = (list.height.saturating_sub(1) as usize).div_ceil(stride);
        let top = ids
            .iter()
            .position(|&id| id == focus)
            .unwrap_or(0)
            .saturating_add(1)
            .saturating_sub(room);
        for (j, &id) in ids.iter().skip(top).take(room).enumerate() {
            let target = row(list, (j * stride) as u16 + 1);
            let (label, tint) = match tab {
                Tab::Activity => (
                    format!(
                        "[{}] {} · {}",
                        if self.state.checked[id] { "x" } else { " " },
                        CHECKS[id].name,
                        CHECKS[id].os
                    ),
                    if self.state.checked[id] {
                        SUCCESS
                    } else {
                        TEXT
                    },
                ),
                _ => {
                    let c = &CHECKS[id];
                    let status = if c.passed { "✓ Passed" } else { "× Failed" };
                    let label = if list.width >= 51 {
                        format!("{:<20} {:<8} {:>6}  {status}", c.name, c.os, c.duration)
                    } else {
                        format!(
                            "{} {:<18} {}",
                            if c.passed { "✓" } else { "×" },
                            c.name,
                            c.os
                        )
                    };
                    (label, if c.passed { SUCCESS } else { DANGER })
                }
            };
            let (mark, style) = if id == focus {
                ("›", selected())
            } else {
                (" ", ink(tint))
            };
            line(f, target, format!("{mark} {label}"), style);
            self.hits.push((target, Hit::Row(id)));
        }
        let text = match tab {
            Tab::Activity => CHECKS[i].task.to_owned(),
            _ => {
                let c = &CHECKS[i];
                format!(
                    "{} · {} · {}\n{}\n\n{}",
                    c.name, c.os, c.duration, c.log, c.task
                )
            }
        };
        let border = if list.y == info.y {
            Borders::LEFT
        } else {
            Borders::TOP
        };
        let block = Block::default()
            .style(Style::default().bg(color(SURFACE_STRONG)))
            .borders(border)
            .border_style(ink(SCROLL_TRACK));
        let inner = block.inner(info).inner(Margin::new(1, 0));
        f.render_widget(block, info);
        self.text(f, inner, &text);
    }
}
