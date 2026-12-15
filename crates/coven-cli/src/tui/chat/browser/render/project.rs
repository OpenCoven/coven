use super::*;
use crate::tui::chat::browser::github::SUGGESTIONS;

impl Browser {
    pub(super) fn project(&mut self, f: &mut Frame, body: Rect) {
        let reader = self.github.reader();
        if reader.items().is_empty() {
            self.picker(f, body);
            return;
        }
        if !self.github.directory() {
            self.document(f, body);
            return;
        }
        let body = body.inner(Margin::new(body.width.saturating_sub(146) / 2, 0));
        let items = reader.items();
        let focus = reader.index();
        let readme = self.github.readme();
        let split = !readme.is_empty() && body.width >= 90;
        let body = if split {
            body
        } else {
            body.inner(Margin::new(body.width.saturating_sub(98) / 2, 0))
        };
        let width = if split {
            (body.width / 3).clamp(32, 52)
        } else {
            body.width.min(98)
        };
        let list = Rect::new(body.x, body.y, width, body.height);
        fill(f, list, SURFACE_STRONG);
        let path = self.github.path().unwrap_or_default();
        line(f, row(list, 0), format!("  {path}"), strong());
        line(
            f,
            row(list, 1),
            format!("  Files    {} / {}", focus + 1, items.len()),
            ink(DIM),
        );
        let room = list.height as usize - 3;
        let top = focus
            .saturating_sub(room / 3)
            .min(items.len().saturating_sub(room));
        for (n, item) in items.iter().skip(top).take(room).enumerate() {
            let id = n + top;
            let dir = item.text.ends_with('/');
            let mark = if id == focus { "›" } else { " " };
            let icon = if dir { "▸" } else { "·" };
            let style = if id == focus {
                selected()
            } else if dir {
                ink(PRIMARY)
            } else {
                ink(TEXT)
            };
            let r = row(list, 3 + n as u16);
            line(f, r, format!(" {mark} {icon} {}", item.text), style);
            self.hits.push((r, Hit::Row(id)));
        }
        if split {
            let pane = Rect::new(
                list.right() + 2,
                body.y,
                body.width - width - 2,
                body.height,
            );
            line(
                f,
                row(pane, 0),
                "  README   ·   R to read in full",
                strong(),
            );
            self.hits.push((pane, Hit::Key(K::Char('r'))));
            let inner = pane.inner(Margin::new(0, 2));
            self.document_layout.preview(f, inner, readme);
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
