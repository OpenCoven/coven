use super::*;

impl Browser {
    pub(super) fn library_pages(&mut self, f: &mut Frame, body: Rect, at: usize) {
        let area = body.inner(Margin::new(body.width.saturating_sub(94) / 2, 0));
        let [title, description, list, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(2),
            Constraint::Length(1),
        ])
        .areas(area);
        line(
            f,
            title,
            format!(" ◆ Pages    ·    {} in this project", self.shelf.docs.len()),
            strong(),
        );
        line(
            f,
            description,
            " Enter opens  ·  P saves from the page",
            ink(DIM),
        );
        fill(f, list, SURFACE_STRONG);
        if self.shelf.docs.is_empty() {
            line(
                f,
                row(list, 1),
                " No pages yet · G create · I import",
                ink(TEXT),
            );
        }
        let shown = usize::from(list.height);
        let start = (at + 1).saturating_sub(shown);
        for (n, doc) in self.shelf.docs.iter().enumerate().skip(start).take(shown) {
            let rect = row(list, (n - start) as u16);
            let saved = if self.shelf.saved(doc.id) {
                "Saved"
            } else {
                "Draft"
            };
            let selected_row = at == n;
            let flag = if selected_row { "›" } else { " " };
            let tag = if doc.imported {
                "Chat"
            } else if doc.source.is_some() {
                "GitHub"
            } else {
                "Local"
            };
            let width = rect.width as usize;
            let tag = if width >= 54 {
                format!("  ·  {tag:<6}")
            } else {
                String::new()
            };
            let prefix = format!(" {flag} {saved}{tag}   ");
            let name = project::short(&doc.page.title, width.saturating_sub(prefix.width() + 1));
            line(
                f,
                rect,
                format!("{prefix}{name}"),
                if selected_row { selected() } else { ink(TEXT) },
            );
            self.hits.push((rect, Hit::Page(n)));
        }
        let note = self
            .shelf
            .error
            .unwrap_or(" Saved snapshots stay local  ·  Drafts last until reset or exit");
        line(
            f,
            footer,
            note,
            ink(if self.shelf.error.is_some() {
                DANGER
            } else {
                DIM
            }),
        );
    }
}
