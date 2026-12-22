//! One bounded projection of the events chat already receives. The only
//! interaction a generated row can request is inspection in session review.
use super::{checklist::Binding, edits::Reports, session::Review, Browser, Location, Tab, K};
use crate::{
    store::{EventRecord, SessionRecord},
    theme::{
        self, ratatui_color as color, ratatui_style as ink, DANGER, PRIMARY_STRONG, SCROLL_TRACK,
        SUCCESS, SURFACE_STRONG, TEXT, TEXT_DIM,
    },
    tui::chat::render::ChatAction,
};
use ratatui::{
    layout::Rect,
    style::Style,
    text::{Line, Span},
    Frame,
};
use unicode_width::UnicodeWidthStr;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Record {
    tab: Tab,
    key: String,
    event: Option<String>,
}

impl Record {
    pub(super) fn locate(&self, review: &Review) -> Option<Location> {
        if review.links.get(&self.key) != self.event.as_ref() {
            return None;
        }
        let index = review.pages[self.tab.index() - 1]
            .iter()
            .position(|row| row.id == self.key)?;
        Some(Location {
            tab: self.tab,
            index,
            ..Default::default()
        })
    }
}

struct Item {
    record: Record,
    seq: i64,
    label: &'static str,
    detail: String,
    failed: bool,
    symbol: &'static str,
    tone: theme::Rgb,
}

pub(super) struct Activity {
    binding: Binding,
    root: String,
    harness: String,
    reports: Reports,
    cursor: Option<i64>,
    approved: bool,
    denial_seq: i64,
    items: Vec<Item>,
    selected: Option<Record>,
    visible: bool,
}

impl Activity {
    pub(super) fn approve(&mut self, launch: &SessionRecord) {
        if self.binding == Binding::new(launch) {
            self.approved = true;
            self.update();
        }
    }
    fn update(&mut self) {
        self.items.clear();
        let reports = &self.reports;
        for run in &reports.commands.entries {
            let at = run.end.as_ref().unwrap_or(&run.start);
            self.items.push(Item {
                record: Record {
                    tab: Tab::Evidence,
                    key: run.id().into(),
                    event: Some(at.event.clone()),
                },
                seq: at.seq,
                label: run.label(),
                detail: run.command().replace('\n', " "),
                failed: run.failed(),
                tone: if run.failed() {
                    DANGER
                } else if run.needs_attention() {
                    PRIMARY_STRONG
                } else {
                    SUCCESS
                },
                symbol: if run.failed() {
                    "×"
                } else if run.needs_attention() {
                    "·"
                } else {
                    "✓"
                },
            });
        }
        for file in &reports.files {
            self.items.push(Item {
                record: Record {
                    tab: Tab::Changes,
                    key: file.key(),
                    event: Some(file.event.clone()),
                },
                seq: file.seq,
                label: "File edit",
                detail: file.path.clone(),
                failed: false,
                symbol: "±",
                tone: PRIMARY_STRONG,
            });
        }
        if let Some((id, reason)) = &reports.last_denial {
            self.items.push(Item {
                record: Record {
                    tab: Tab::Overview,
                    key: "reported-denial".into(),
                    event: Some(id.clone()),
                },
                seq: self.denial_seq,
                label: "Blocked action",
                detail: (*reason).into(),
                failed: true,
                symbol: "×",
                tone: DANGER,
            });
        }
        if self.approved {
            self.items.push(Item {
                record: Record {
                    tab: Tab::Evidence,
                    key: "work-grant".into(),
                    event: None,
                },
                seq: 0,
                label: "Approved here",
                detail: if self.harness == "agy" {
                    "One file-edit turn"
                } else {
                    "One workspace-write turn"
                }
                .into(),
                failed: false,
                symbol: "◆",
                tone: PRIMARY_STRONG,
            });
        }
        self.items.sort_by_key(|i| std::cmp::Reverse(i.seq));
        if let Some(selected) = &self.selected {
            self.selected = self
                .items
                .iter()
                .find(|i| i.record.key == selected.key)
                .or_else(|| self.items.first())
                .map(|i| i.record.clone());
        }
    }

    fn index(&self) -> usize {
        self.items
            .iter()
            .position(|i| self.selected.as_ref() == Some(&i.record))
            .or_else(|| self.items.iter().position(|i| i.failed))
            .unwrap_or(0)
    }
}

impl Browser {
    pub(in crate::tui::chat) fn bind_activity(&mut self, s: &SessionRecord) {
        self.activity = s.archived_at.is_none().then(|| Activity {
            binding: Binding::new(s),
            root: s.project_root.clone(),
            harness: s.harness.clone(),
            reports: Reports::default(),
            cursor: None,
            approved: false,
            denial_seq: 0,
            items: Vec::new(),
            selected: None,
            visible: false,
        });
    }

    pub(in crate::tui::chat) fn record_activity(&mut self, event: &EventRecord, data: &str) {
        let Some(a) = &mut self.activity else { return };
        if a.binding.session != event.session_id || a.cursor.is_some_and(|n| event.seq <= n) {
            return;
        }
        a.cursor = Some(event.seq);
        let last = a.reports.commands.entries.back().map(|r| r.start.seq);
        a.reports.observe(&a.harness, &a.root, event, data);
        if a.reports
            .last_denial
            .as_ref()
            .is_some_and(|(id, _)| *id == event.id)
        {
            a.denial_seq = event.seq;
        }
        // Avoid rebuilding rows on every token of a streaming reply.
        let runs = &a.reports.commands.entries;
        if event.kind == "input"
            || event.seq == a.denial_seq
            || runs.back().map(|r| r.start.seq) != last
            || runs
                .iter()
                .any(|r| r.end.as_ref().is_some_and(|end| end.seq == event.seq))
            || a.reports.files_changed
        {
            a.update();
        }
    }

    pub(in crate::tui::chat) fn activity_focused(&self) -> bool {
        self.activity
            .as_ref()
            .is_some_and(|a| a.visible && a.selected.is_some())
    }
    pub(in crate::tui::chat) fn blur_activity(&mut self) {
        if let Some(a) = &mut self.activity {
            a.selected = None;
            a.visible = false;
        }
    }
    pub(in crate::tui::chat) fn activity_key(&mut self, key: K) -> bool {
        let Some(a) = self
            .activity
            .as_mut()
            .filter(|a| a.visible && !a.items.is_empty())
        else {
            return false;
        };
        let i = a.index();
        match key {
            K::BackTab => {
                a.selected = if a.selected.is_some() {
                    None
                } else {
                    Some(a.items[i].record.clone())
                }
            }
            _ if a.selected.is_none() => return false,
            K::Up => a.selected = Some(a.items[i.saturating_sub(1)].record.clone()),
            K::Down => a.selected = Some(a.items[(i + 1).min(a.items.len() - 1)].record.clone()),
            K::Esc | K::Tab => a.selected = None,
            K::Enter => self.inspect_activity(i),
            _ => {
                a.selected = None;
                return false;
            }
        }
        true
    }
    pub(in crate::tui::chat) fn inspect_activity(&mut self, index: usize) {
        let Some(a) = self.activity.as_ref().filter(|a| a.visible) else {
            return;
        };
        let Some(item) = a.items.get(index) else {
            return;
        };
        let binding = a.binding.clone();
        let record = item.record.clone();
        self.blur_activity();
        self.open_session(Some(&binding.session), None);
        if self.open && self.panel.busy() {
            self.panel.binding = Some(binding);
            self.panel.inspect = Some(record);
        }
    }
}

impl Browser {
    pub(in crate::tui::chat) fn render_activity(
        &mut self,
        f: &mut Frame,
        area: Rect,
        session: Option<&str>,
        harness: Option<&str>,
        hits: &mut Vec<(Rect, ChatAction)>,
    ) -> Rect {
        let Some(a) = &mut self.activity else {
            return area;
        };
        a.visible = !a.items.is_empty()
            && area.width >= 38
            && area.height >= 5
            && session == Some(&a.binding.session)
            && harness == Some(a.harness.as_str());
        if !a.visible {
            a.selected = None;
            return area;
        }
        let index = a.index();
        let current = &a.items[index];
        let count = a.items.len();
        let focused = a.selected.is_some();
        // Keep the transcript at full width. Only spend extra rows while
        // browsing, and leave at least two thirds of the pane for chat.
        let expanded = focused && area.width >= 60 && area.height >= 9;
        let shown = if expanded {
            count.min(usize::from(area.height / 3 - 1)).min(6)
        } else {
            0
        };
        let mut chat = area;
        let height = 1 + shown as u16;
        chat.height -= height;
        let panel = Rect::new(area.x, chat.bottom(), area.width, height);
        f.buffer_mut()
            .set_style(panel, Style::default().bg(color(SURFACE_STRONG)));
        let row = |n: u16| Rect::new(panel.x, panel.y + n, panel.width, 1);
        let partial = a.reports.partial || a.reports.commands.partial;
        if !expanded {
            let hint = match (focused, area.width) {
                (true, _) => " Enter ",
                (_, 60..) => " Shift+Tab Activity  ",
                _ => " ⇧Tab ",
            };
            let source = if current.record.event.is_some() {
                " · reported"
            } else {
                ""
            };
            let name = format!(" {} {}{source}", current.symbol, current.label);
            let detail = short_detail(&name, &current.detail, panel.width, hint.width());
            f.render_widget(
                Line::from(vec![
                    Span::styled(name, ink(current.tone).bold()),
                    Span::styled(detail, ink(TEXT)),
                    Span::styled(hint, ink(TEXT_DIM)),
                ]),
                panel,
            );
            let toggle = Rect::new(
                panel.right() - hint.width() as u16,
                panel.y,
                hint.width() as u16,
                1,
            );
            if !focused {
                hits.push((toggle, ChatAction::Activity));
            }
            hits.push((
                Rect {
                    width: if focused {
                        panel.width
                    } else {
                        panel.width - toggle.width
                    },
                    ..panel
                },
                ChatAction::Inspect(index),
            ));
            return chat;
        }

        let title = if partial {
            "Recent activity · partial"
        } else {
            "Session activity"
        };
        let caption = format!("  {title}  {} / {count}  ·  reports unverified", index + 1);
        f.render_widget(Line::styled(caption.as_str(), ink(TEXT).bold()), row(0));
        // One mark per record, in the same order as the rows below.
        if caption.width() + count + 4 <= usize::from(panel.width) {
            let start = panel.right() - count as u16 - 2;
            for (id, item) in a.items.iter().enumerate() {
                let cell = Rect::new(start + id as u16, panel.y, 1, 1);
                let mark = if id == index { "█" } else { "▄" };
                f.render_widget(Line::styled(mark, ink(item.tone)), cell);
                hits.push((cell, ChatAction::Inspect(id)));
            }
        }
        let first = index.saturating_sub(shown / 2).min(count - shown);
        for (id, item) in a.items.iter().enumerate().skip(first).take(shown) {
            let marker = if id == index { "›" } else { " " };
            let key = if item.record.event.is_some() {
                format!(" #{}  ", item.seq)
            } else {
                " local  ".into()
            };
            let name = format!(" {marker} {} {}", item.symbol, item.label);
            let detail = short_detail(&name, &item.detail, panel.width, key.width());
            let rect = row(1 + (id - first) as u16);
            if id == index {
                f.buffer_mut()
                    .set_style(rect, Style::default().bg(color(SCROLL_TRACK)));
            }
            f.render_widget(
                Line::from(vec![
                    Span::styled(name, ink(item.tone).bold()),
                    Span::styled(detail, ink(TEXT)),
                    Span::styled(key, ink(TEXT_DIM)),
                ]),
                rect,
            );
            hits.push((rect, ChatAction::Inspect(id)));
        }
        chat
    }
}

fn short_detail(prefix: &str, value: &str, width: u16, reserved: usize) -> String {
    let space = usize::from(width).saturating_sub(prefix.width() + reserved);
    if space < 6 {
        return " ".repeat(space);
    }
    let detail = super::render::short(value, space - 4);
    format!(
        "  {detail}{}",
        " ".repeat((space - 2).saturating_sub(detail.width()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::chat::app::tests::{output_event, test_session};

    #[test]
    fn split_edit_keeps_first_event_and_grants_require_the_exact_launch() {
        let mut browser = Browser::default();
        let mut session = test_session("s", "codex", "demo", "running");
        browser.bind_activity(&session);
        let first = output_event(1, "s", "");
        let patch = format!("apply patch\npatch: completed\n/tmp/project/sample.py\ndiff --git a/sample.py b/sample.py\nindex {}..{} 100644\n--- a/sample.py\n+++ b/sample.py\n@@ -1 +1 @@\n-old\n", super::super::edits::blob("old\n"), super::super::edits::blob("new\n"));
        browser.record_activity(&first, &patch);
        assert!(browser.activity.as_ref().unwrap().items.is_empty());
        browser.record_activity(&output_event(2, "s", ""), "+new\n\n");
        let items = &browser.activity.as_ref().unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].record.event.as_ref(), Some(&first.id));
        session.project_root = "/different".into();
        browser.approved_work(session.clone());
        browser.record_activity(&output_event(3, "s", ""), "exec\nls in /tmp/project\n");
        assert_eq!(browser.activity.as_ref().unwrap().items.len(), 2);
        session.project_root = "/tmp/project".into();
        browser.approved_work(session);
        assert_eq!(
            browser.activity.unwrap().items.last().unwrap().record.key,
            "work-grant"
        );
    }
}
