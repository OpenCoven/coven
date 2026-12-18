use super::*;
use unicode_width::UnicodeWidthChar;

// Preserve both the project and the leaf, including the file extension.
pub(in crate::tui::chat::browser) fn short(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    let budget = width.saturating_sub(1);
    let mut left = budget * 2 / 5;
    let mut right = budget - left;
    let mut first = 0;
    let mut last = s.len();
    for (i, c) in s.char_indices() {
        let w = c.width().unwrap_or_default();
        if w > left {
            break;
        }
        first = i + c.len_utf8();
        left -= w;
    }
    for (i, c) in s.char_indices().rev() {
        let w = c.width().unwrap_or_default();
        if w > right {
            break;
        }
        last = i;
        right -= w;
    }
    format!("{}…{}", &s[..first], &s[last..])
}

impl Browser {
    pub(super) fn project(&mut self, f: &mut Frame, body: Rect) {
        if let Some(i) = self.project_view.library_index {
            self.library(f, body, i);
            return;
        }
        if self.github.reader().busy() || self.github.failed() {
            let area = body.inner(Margin::new(
                body.width.saturating_sub(90) / 2,
                body.height.saturating_sub(8) / 2,
            ));
            fill(f, area, SURFACE_STRONG);
            let failed = self.github.failed();
            let (title, action) = if failed {
                ("  ◇  Preview unavailable", "  T Retry · W Open in browser")
            } else {
                ("  ◇  Reading GitHub…", "  Esc Cancel")
            };
            line(f, row(area, 1), title, strong());
            line(
                f,
                row(area, 3),
                format!("  {}", short(&self.project_url(), area.width as usize - 4)),
                ink(TEXT),
            );
            line(f, row(area, 5), action, ink(PRIMARY));
            return;
        }
        if self.github.current().is_none() {
            self.picker_body(f, body);
            return;
        }
        let root = self.github.root().unwrap_or_default();
        let branch = self.github.branch();
        let path = self
            .github
            .relative()
            .unwrap_or_else(|| self.github.path().unwrap_or_default());
        let crumb = [root, branch, path]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join("  ›  ");
        let title = row(body, 0);
        line(
            f,
            title,
            format!(" ◆  {}", short(&crumb, body.width as usize - 5)),
            strong(),
        );
        self.hits.push((title, Hit::Key(K::Backspace)));
        let pad = if body.height >= 13 { 2 } else { 1 };
        let body = Rect::new(body.x, body.y + pad, body.width, body.height - pad);
        let dir = self.github.directory();
        let preview = !self.github.readme().is_empty();
        let has_files = !self.github.listing().is_empty();
        let split = has_files && (!dir || preview) && body.width >= 89;
        let tree = self.project_view.tree.is_some() || self.mode == Some(Mode::Filter);
        let mut pane = body;
        if split || dir || tree {
            let width = if split {
                (body.width / 3).clamp(30, 54)
            } else {
                body.width
            };
            let list = Rect::new(body.x, body.y, width, body.height);
            self.file_list(f, list, dir || tree);
            if !split {
                return;
            }
            pane = Rect::new(
                list.right() + 2,
                body.y,
                body.width - width - 2,
                body.height,
            );
        }
        if dir {
            line(
                f,
                row(pane, 0),
                "  README   ·   R to read in full",
                strong(),
            );
            self.hits.push((pane, Hit::Key(K::Char('r'))));
            self.document_layout
                .preview(f, pane.inner(Margin::new(0, 2)), self.github.readme());
        } else if self.github.numbered() {
            let n = self.github.reader().index() + 1;
            let total = self.github.reader().items().len();
            let suffix = if self.github.shortened() {
                " · partial · W web".to_owned()
            } else {
                format!("   ·   {}%", n * 100 / total)
            };
            line(
                f,
                row(pane, 0),
                format!("  Line {n} / {total}{suffix}"),
                ink(PRIMARY),
            );
            self.render_source(
                f,
                Rect::new(pane.x, pane.y + 1, pane.width, pane.height - 1),
            );
        } else {
            self.document(f, pane);
        }
    }
    fn file_list(&mut self, f: &mut Frame, list: Rect, active: bool) {
        fill(f, list, SURFACE_STRONG);
        let entries = self.entries();
        let items = self.github.listing();
        let cursor = self.project_view.tree.unwrap_or_else(|| {
            if self.github.directory() {
                self.github.reader().index()
            } else {
                items
                    .iter()
                    .position(|i| i.link.as_ref().map(|u| u.as_str()) == self.github.current())
                    .unwrap_or_default()
            }
        });
        let focus = entries
            .iter()
            .position(|&id| id == cursor)
            .unwrap_or_default();
        let filter = if self.mode == Some(Mode::Filter) {
            &self.input
        } else {
            &self.project_view.filter
        };
        let label = if entries.is_empty() {
            "  No matching files".to_owned()
        } else if filter.is_empty() {
            format!(
                "  Files    {} / {}{}",
                focus + 1,
                entries.len(),
                if self.github.directory() && self.github.shortened() {
                    " · truncated"
                } else {
                    ""
                }
            )
        } else {
            format!(
                "  {} {}  ·  {}",
                entries.len(),
                if entries.len() == 1 { "file" } else { "files" },
                filter
            )
        };
        line(
            f,
            row(list, 0),
            label,
            if active { strong() } else { ink(DIM) },
        );
        let offset = if list.height >= 11 { 2 } else { 1 };
        let room = (list.height - offset) as usize;
        let top = focus
            .saturating_sub(room / 3)
            .min(entries.len().saturating_sub(room));
        for (n, &id) in entries.iter().skip(top).take(room).enumerate() {
            let name = &items[id].text;
            let dir = name.ends_with('/');
            let mark = if top + n == focus { "›" } else { " " };
            let icon = if dir { "▸" } else { "·" };
            let style = if top + n == focus && active {
                selected()
            } else if top + n == focus {
                strong()
            } else if dir {
                ink(PRIMARY)
            } else {
                ink(TEXT)
            };
            let r = row(list, offset + n as u16);
            line(
                f,
                r,
                format!(" {mark} {icon} {}", short(name, list.width as usize - 6)),
                style,
            );
            self.hits.push((r, Hit::Entry(id)));
        }
    }
    fn library(&mut self, f: &mut Frame, pane: Rect, i: usize) {
        let lib = &self.project_view.library;
        fill(f, pane, SURFACE_STRONG);
        line(f, row(pane, 0), "  ◆  GitHub library", strong());
        if lib.entries().next().is_none() {
            line(f, row(pane, 2), "  P saves a reading position", ink(DIM));
        }
        let top = i.saturating_sub(pane.height as usize / 3);
        for (n, p) in lib
            .entries()
            .enumerate()
            .skip(top)
            .take(pane.height as usize - 2)
        {
            let r = row(pane, 2 + (n - top) as u16);
            let tag = if n < lib.saved.len() {
                "★ Saved "
            } else {
                "  Recent"
            };
            let title = short(p.path(), pane.width as usize - 19);
            line(
                f,
                r,
                format!(" {tag}  {title}  · {}", p.index + 1),
                if i == n { selected() } else { ink(TEXT) },
            );
            self.hits.push((r, Hit::Saved(n)));
        }
    }
    pub(super) fn picker(&mut self, f: &mut Frame, area: Rect, active: bool) {
        use crate::tui::chat::render::shortcut;
        let compact = area.width < 32 || area.height < 12;
        let editing = self.mode == Some(Mode::Project);
        let busy = self.busy();
        let inset = if area.width < 39 { 1 } else { 2 };
        let footer = row(area, area.height - 1);
        let header = row(area, 0);
        let field_height = if area.height >= 12 { 3 } else { 1 };
        let field = Rect::new(area.x, footer.y - field_height, area.width, field_height);
        let body = Rect::new(
            area.x,
            header.bottom(),
            area.width,
            field.y - header.bottom(),
        );
        let buf = f.buffer_mut();
        buf.set_style(area, Style::default().bg(Surface::Ground.color()));
        for band in [header, field] {
            buf.set_style(band, Style::default().bg(Surface::Card.color()));
        }

        // Match the chat status bar. Keep the shortcut targets separate from
        // the label, including when the terminal is too narrow for provenance.
        let mut right = header.right() - inset;
        if !editing {
            for (key, label) in [(K::Char('.'), ". Menu"), (K::F(2), "F2 Chat")] {
                if (key == K::Char('.') && (busy || area.width < 32)) || right - header.x < 16 {
                    continue;
                }
                let width = label.width() as u16;
                let button = Rect::new(right - width, header.y, width, 1);
                f.render_widget(shortcut(label), button);
                self.hits.push((button, Hit::Key(key)));
                right = button.x - 2;
            }
        }
        let title = Rect::new(header.x + inset, header.y, right - header.x - inset, 1);
        let mut spans = vec![Span::styled("GitHub", strong())];
        if title.width >= 28 {
            spans.push(Span::styled("  ·  Public, read only", ink(DIM)));
        } else if title.width >= 20 {
            spans.push(Span::styled("  ·  Read only", ink(DIM)));
        }
        f.render_widget(Line::from(spans), title);
        self.picker_body(f, body);

        let input = row(field, field_height / 2);
        if editing {
            self.input_field(f, input, if compact { "/ " } else { "  /  " });
        } else {
            let prompt = if busy {
                "Searching GitHub…"
            } else if area.width >= 41 {
                "Search GitHub or enter owner/repo"
            } else if area.width >= 26 {
                "Search or owner/repo"
            } else {
                "Search"
            };
            let lead = if compact { " / " } else { "  /  " };
            f.render_widget(
                Line::from(vec![
                    Span::styled(lead, ink(PRIMARY).bold()),
                    Span::styled(prompt, ink(crate::theme::DIM)),
                ]),
                input,
            );
            if !busy {
                self.hits.push((field, Hit::Key(K::Char('/'))));
            }
        }

        let mut x = footer.x + inset;
        let gap = if area.width < 39 { 1 } else { 3 };
        let mut hint = |key: K, label: &str| {
            let width = label.width() as u16;
            if x + width > footer.right() {
                return;
            }
            let button = Rect::new(x, footer.y, width, 1);
            f.render_widget(shortcut(label), button);
            self.hits.push((button, Hit::Key(key)));
            x = button.right() + gap;
        };
        if editing || busy {
            if editing {
                hint(
                    K::Enter,
                    if compact {
                        "↵ Find"
                    } else {
                        "Enter Search or open"
                    },
                );
            }
            hint(K::Esc, if compact { "Esc Back" } else { "Esc Cancel" });
        } else {
            if area.width < 17 {
                hint(K::F(2), "F2 Chat");
            }
            hint(K::Enter, if compact { "↵ Open" } else { "Enter Open" });
            hint(K::Char('/'), "/ Search");
            hint(K::Char('b'), "B Saved");

            if !self.project_view.results.is_empty() {
                hint(K::Esc, "Esc Back");
            }
        }
        if !editing && !busy && (!self.notice.is_empty() || active) {
            let msg = if self.notice.is_empty() {
                "Reply in progress"
            } else {
                &self.notice
            };
            if x + msg.width() as u16 + inset <= footer.right() {
                f.render_widget(
                    Line::styled(msg, ink(DIM)).right_aligned(),
                    footer.inner(Margin::new(inset, 0)),
                );
            } else {
                let notice = row(body, 0);
                f.render_widget(ratatui::widgets::Clear, notice);
                line(
                    f,
                    notice,
                    format!(" {}", short(msg, notice.width as usize - 2)),
                    ink(DIM).bg(Surface::Ground.color()),
                );
            }
        }
    }

    fn picker_body(&mut self, f: &mut Frame, body: Rect) {
        let view = &self.project_view;
        let count = view.choice_count();
        let idle = self.mode.is_none() && !self.busy();
        let compact = body.width < 32 || body.height < 7;
        let visible = if compact {
            1.min(count)
        } else {
            count.min(usize::from(body.height - 4)).min(8)
        };
        let list_height = visible as u16 + u16::from(!compact);
        let canvas = Rect::new(body.x, body.y, body.width, body.height - list_height);
        let list = Rect::new(body.x, canvas.bottom(), body.width, list_height);
        // Reserve a little breathing room around the scene just as chat does.
        let pad = u16::from(canvas.height >= 9);
        self.ambient.draw(
            f.buffer_mut(),
            canvas,
            canvas.inner(Margin::new(0, pad)),
            &[],
            idle,
        );
        if !compact {
            let heading = if !view.results.is_empty() {
                format!("Search results  {} / {count}", self.suggestion + 1)
            } else if view.origin.is_some() {
                "Current repository".into()
            } else {
                "OpenCoven projects".into()
            };
            line(f, row(list, 0), format!("  {heading}"), ink(TEXT).bold());
        }
        let first = self
            .suggestion
            .saturating_sub(visible / 2)
            .min(count - visible);
        for i in first..first + visible {
            let Some(name) = view.name(i) else { continue };
            let active = idle && i == self.suggestion;
            let rect = row(list, u16::from(!compact) + (i - first) as u16);
            let lead = match (compact, active) {
                (true, true) => "› ",
                (true, false) => "  ",
                (false, true) => "  › ",
                (false, false) => "    ",
            };
            let label = short(name, usize::from(list.width) - lead.width());
            let style = if active {
                ink(TEXT).bold().bg(Surface::Selection.color())
            } else {
                ink(DIM)
            };
            line(f, rect, format!("{lead}{label}"), style);
            if idle {
                self.hits.push((rect, Hit::Row(i)));
            }
        }
    }
}
