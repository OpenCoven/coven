use super::*;
use crate::tui::chat::browser::github::SUGGESTIONS;
use unicode_width::UnicodeWidthChar;

// Preserve both the project and the leaf, including the file extension.
pub(super) fn short(s: &str, width: usize) -> String {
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
            self.picker(f, body);
            return;
        }
        let body = body.inner(Margin::new(body.width.saturating_sub(172) / 2, 0));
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
                body.width.min(110)
            };
            let x = if split {
                body.x
            } else {
                body.x + (body.width - width) / 2
            };
            let list = Rect::new(x, body.y, width, body.height);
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
    fn library(&mut self, f: &mut Frame, body: Rect, i: usize) {
        let pane = body.inner(Margin::new(body.width.saturating_sub(96) / 2, 0));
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
    fn picker(&mut self, f: &mut Frame, body: Rect) {
        let pane = body.inner(Margin::new(
            body.width.saturating_sub(72) / 2,
            body.height.saturating_sub(15) / 2,
        ));
        fill(f, pane, SURFACE_STRONG);
        let roomy = pane.height >= 13;
        let y = u16::from(roomy);
        line(f, row(pane, y), "  ◆  GitHub projects", strong());
        let field = row(pane, y + 1 + y);
        line(f, field, "  O   Organization/Repo", selected());
        self.hits.push((field, Hit::Key(K::Char('o'))));
        let start = y + 3 + y;
        line(
            f,
            row(pane, start - 1),
            "  Explore a public repository",
            ink(DIM),
        );
        for (i, name) in SUGGESTIONS.iter().enumerate() {
            let active = i == self.suggestion;
            let r = row(pane, start + (i as u16) * (1 + y) + y);
            let mark = if active { "›" } else { " " };
            line(
                f,
                r,
                format!("  {mark}  {name}"),
                if active { selected() } else { ink(TEXT) },
            );
            self.hits.push((r, Hit::Row(i)));
        }
        if roomy {
            line(
                f,
                row(pane, pane.height - 2),
                "  Enter to explore here   ·   W for the full GitHub page",
                ink(DIM),
            );
        }
    }
}
