//! Native view over the same scoped reply model used by other renderers.
use crate::{store, theme};
pub(super) use coven_workspace::view::View as Workspace;
use coven_workspace::{view::Input, Execution, Scope};
use crossterm::event::KeyCode;
use ratatui::{
    layout::{Constraint, Layout, Margin},
    style::{Modifier, Style},
    text::Line,
    widgets::{Paragraph, Wrap},
    Frame,
};

pub(super) trait ChatWorkspace {
    fn bind(&mut self, session: &store::SessionRecord);
    fn on_key(&mut self, key: KeyCode);
    fn render(&mut self, f: &mut Frame, active: bool);
    fn render_records(&mut self, f: &mut Frame, active: bool);
}
impl ChatWorkspace for Workspace {
    fn bind(&mut self, session: &store::SessionRecord) {
        self.bind_scope(Scope {
            session: session.id.clone(),
            conversation: session.conversation_id.clone(),
            harness: session.harness.clone(),
        });
    }
    fn on_key(&mut self, key: KeyCode) {
        self.key(match key {
            KeyCode::Char(c) => Input::Char(c),
            KeyCode::Esc => Input::Esc,
            KeyCode::Left => Input::Left,
            KeyCode::Right => Input::Right,
            KeyCode::Up => Input::Up,
            KeyCode::Down => Input::Down,
            KeyCode::Enter => Input::Enter,
            KeyCode::Backspace => Input::Backspace,
            KeyCode::Tab => Input::Tab,
            KeyCode::PageUp => Input::PageUp,
            KeyCode::PageDown => Input::PageDown,

            _ => return,
        })
    }
    fn render_records(&mut self, f: &mut Frame, active: bool) {
        let area = f.area();
        let [header, body, footer] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(3),
        ])
        .areas(area);
        let title = theme::ratatui_style(theme::TEXT).add_modifier(Modifier::BOLD);
        let dim = theme::ratatui_style(theme::TEXT_DIM);
        let hint = theme::ratatui_style(theme::PRIMARY_STRONG).add_modifier(Modifier::BOLD);
        let tabs = if area.width < 48 {
            "1 Move  2 Edit  3 Signals  4 Sources"
        } else {
            "1 Handoff   2 Change   3 Signals   4 Sources"
        };
        let count = self.board.unresolved();
        let heading = format!("  COVEN  /  {count} unresolved   /reset");
        f.render_widget(
            Paragraph::new(vec![
                Line::styled(heading, title),
                Line::styled(format!("  {tabs}"), dim),
            ]),
            header,
        );
        let body = body.inner(Margin::new(2, 0));
        let split = area.width >= 106 && area.height >= 24;
        let [left, right] =
            Layout::horizontal([Constraint::Percentage(54), Constraint::Min(0)]).areas(body);
        let selected = self.board.selected();
        let visible = self.board.visible();
        if split || (!self.reading && !self.reader.active) {
            let mut rows = vec![];
            let mut last = None;
            let mut focus = 0;
            for &i in &visible {
                let record = &self.board.records()[i];
                if last != Some(record.section) && !self.board.compact() {
                    if last.is_some() {
                        rows.push(Line::default());
                    }
                    rows.push(Line::styled(record.section.name(), title));
                    last = Some(record.section);
                }
                let current = selected == Some(record);
                if current {
                    focus = rows.len();
                }
                let mark = if current { "›" } else { " " };
                rows.push(Line::styled(
                    format!(
                        "{mark} {:02}  {:15}  {}",
                        i + 1,
                        record.title,
                        record.status.label()
                    ),
                    if current {
                        hint
                    } else {
                        theme::ratatui_style(theme::TEXT)
                    },
                ));
            }
            if rows.is_empty() {
                rows.push(Line::from("No matching records · /reset"));
            }
            let top = (focus + 1).saturating_sub(body.height as usize);
            f.render_widget(
                Paragraph::new(rows).scroll((top as u16, 0)),
                if split { left } else { body },
            );
        }
        if self.reader.active {
            let rect = if split { right } else { body };
            let index = self.reader.index();
            let mut lines = vec![
                Line::styled(self.reader.origin(), title),
                Line::styled(
                    format!(
                        "¶ {} of {}   [ ] History",
                        index + 1,
                        self.reader.items().len()
                    ),
                    dim,
                ),
                Line::default(),
            ];
            for (offset, item) in self
                .reader
                .items()
                .iter()
                .skip(index)
                .take(rect.height as usize)
                .enumerate()
            {
                let prefix = if offset == 0 { "› " } else { "  " };
                lines.push(Line::styled(
                    format!("{prefix}{}", item.text),
                    if offset == 0 {
                        hint
                    } else {
                        theme::ratatui_style(theme::TEXT)
                    },
                ));
                if offset == 0 {
                    if let Some(link) = &item.link {
                        lines.push(Line::styled(format!("↳ {link}"), dim));
                    }
                }
            }
            let page = Paragraph::new(lines).wrap(Wrap { trim: false });
            self.scroll = self.scroll.min(
                page.line_count(rect.width)
                    .saturating_sub(rect.height as usize) as u16,
            );
            f.render_widget(page.scroll((self.scroll, 0)), rect);
        } else if let Some(record) = selected.filter(|_| split || self.reading) {
            let rect = if split { right } else { body };
            let mut lines = vec![
                Line::styled(
                    format!("{}   /   {}", record.title, record.status.label()),
                    title,
                ),
                Line::default(),
            ];
            lines.extend(
                record
                    .detail
                    .lines()
                    .map(|line| Line::from(line.to_string())),
            );
            if split && !self.reading {
                for related in self.board.comparison() {
                    lines.push(Line::default());
                    lines.push(Line::styled(
                        format!("{}   /   {}", related.title, related.status.label()),
                        title,
                    ));
                    lines.extend(
                        related
                            .detail
                            .lines()
                            .map(|s| Line::styled(s.to_string(), dim)),
                    );
                }
            }
            let page = Paragraph::new(lines)
                .style(theme::ratatui_style(theme::TEXT))
                .wrap(Wrap { trim: false });
            self.scroll = self.scroll.min(
                page.line_count(rect.width)
                    .saturating_sub(rect.height as usize) as u16,
            );
            f.render_widget(page.scroll((self.scroll, 0)), rect);
        }
        let prompt = self.command.as_ref().map_or_else(
            || {
                self.notice
                    .unwrap_or(if self.reader.busy() {
                        "Loading…   Esc Cancel"
                    } else if self.reader.active {
                        "P Pin  B Pins  F Find  Enter Follow"
                    } else if self.reading {
                        "Enter Source   O Open   B Pins"
                    } else {
                        "/ Compose  U Undo  Enter Read  O Open"
                    })
                    .to_string()
            },
            |s| format!("{s}▏"),
        );
        let stop = if active { "  Ctrl+C Stop" } else { "" };
        f.render_widget(
            Paragraph::new(vec![
                Line::styled(format!("  {prompt}"), hint),
                Line::styled(format!("  Esc Back   Ctrl+G Chat{stop}"), dim),
            ]),
            footer,
        );
    }
    fn render(&mut self, f: &mut Frame, active: bool) {
        if self.section.is_some()
            && self.displayed.as_ref().is_some_and(|(target, result)| {
                result.is_ok() && Some(target) == self.timeline.selected()
            })
        {
            self.render_records(f, active);
            return;
        }
        let area = f.area();
        let [head, body, foot] = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .areas(area);
        let title = theme::ratatui_style(theme::TEXT).add_modifier(Modifier::BOLD);
        let hint = theme::ratatui_style(theme::HINT_KEY);
        let dim = theme::ratatui_style(theme::TEXT_DIM);
        let main = theme::ratatui_style(theme::TEXT);
        f.render_widget(
            Paragraph::new("  C O V E N   /   Reply with footnotes").style(title),
            head,
        );
        let mut lines = vec![];
        let mut notes = vec![];
        let target = self.timeline.selected();
        let result = self
            .displayed
            .as_ref()
            .filter(|(shown, _)| Some(shown) == target);
        match result {
            None => lines.push(Line::from(if target.is_some() {
                "Checking the daemon…"
            } else if active {
                "Waiting for marked assistant output…"
            } else {
                "No marked reply. Run a turn or /attach a session."
            })),
            Some((_, Err(problem))) => lines.push(Line::from(problem.description())),
            Some((target, Ok(snapshot))) => {
                let reply = &snapshot.reply;
                let label = if reply.label == coven_client::PresentationLabel::DirectQuotation {
                    "Direct quotation"
                } else {
                    "Isolated session output"
                };
                lines.push(Line::styled(
                    if reply.speaker == reply.source {
                        format!("{}   /   Session", reply.source)
                    } else {
                        format!("{}   /   {}", reply.speaker, reply.source)
                    },
                    title,
                ));
                lines.push(Line::styled(format!("{label} · verified"), dim));
                lines.push(Line::default());
                lines.extend(
                    reply
                        .text
                        .lines()
                        .map(|s| Line::styled(s.to_string(), main.add_modifier(Modifier::ITALIC))),
                );
                lines.push(Line::default());
                let execution = match &reply.execution {
                    Execution::NoClaim => "No action claimed".to_string(),
                    Execution::Completed(_) => "Completed · session only".to_string(),
                    Execution::Unknown(reason) => format!("Unknown · {reason}"),
                };
                lines.push(Line::from(format!("01  Execution    {execution}")));
                lines.push(Line::from("02  Sign-in      Unconfirmed"));
                lines.push(Line::from("03  Permission   Unknown"));
                lines.push(Line::from("04  Approval     No linked decision"));
                notes.push(Line::styled("SOURCE   /   Daemon", title));
                notes.push(Line::from(reply.at.clone()));
                notes.push(Line::from(format!("Session   {}", target.scope.session)));
                if let Some(id) = &target.scope.conversation {
                    notes.push(Line::from(format!("Thread    {id}")));
                }
                notes.push(Line::from(format!("Reply     {}", target.event)));
                if let Some(id) = &target.receipt {
                    notes.push(Line::from(format!("Receipt   {id}")));
                }
                notes.push(Line::default());
                notes.push(Line::styled("ACCEPTANCE", title));
                notes.push(Line::from(if reply.can_continue {
                    "Continuation eligible"
                } else {
                    "Continuation unavailable"
                }));
                notes.push(Line::from("A launch binding cannot confirm sign-in. An exit cannot prove a specific change."));
            }
        }
        let body = body.inner(Margin {
            horizontal: 2,
            vertical: 0,
        });
        let split = area.width >= 106 && area.height >= 24 && !notes.is_empty();
        let [left, right] = Layout::horizontal([
            Constraint::Percentage(if split { 55 } else { 100 }),
            Constraint::Min(0),
        ])
        .areas(body);
        if !split {
            lines.push(Line::default());
            lines.append(&mut notes);
        }
        let paragraph = |content, style: Style| {
            Paragraph::new(content)
                .style(style)
                .wrap(Wrap { trim: false })
        };
        let primary = paragraph(lines, main);
        let secondary = paragraph(notes, dim);
        let rows = primary.line_count(left.width).max(if split {
            secondary.line_count(right.width)
        } else {
            0
        });
        self.scroll = self.scroll.min(
            rows.saturating_sub(body.height as usize)
                .min(u16::MAX as usize) as u16,
        );
        f.render_widget(primary.scroll((self.scroll, 0)), left);
        if split {
            f.render_widget(secondary.scroll((self.scroll, 0)), right);
        }
        let keys = if active {
            "Esc Chat   Ctrl+C Stop   R Refresh"
        } else {
            "Esc Chat   R Refresh"
        };
        f.render_widget(
            Paragraph::new(format!("  {keys}\n  ← → Reply  ↑ ↓ Scroll  1–4 Review")).style(hint),
            foot,
        );
    }
}
