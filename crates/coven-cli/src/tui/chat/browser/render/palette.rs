//! These shortcuts are compiled into the application. A page can neither add
//! entries nor bind a key, even while a model reply is pending.
use super::*;

const ROUTES: &[(char, &str)] = &[
    ('7', "Sessions"),
    ('1', "Session review"),
    ('0', "GitHub"),
    ('l', "Saved pages"),
    ('6', "Documentation"),
    ('8', "Quick guide"),
];

impl Browser {
    pub(in crate::tui::chat::browser) fn palette_key(&mut self, key: K) {
        let Some(i) = self.palette else { return };
        let count = ROUTES.len();
        match key {
            K::Down | K::Tab | K::Char('j') => self.palette = Some((i + 1) % count),
            K::Up | K::BackTab | K::Char('k') => self.palette = Some((i + count - 1) % count),
            K::Home => self.palette = Some(0),
            K::End => self.palette = Some(count - 1),
            K::Esc | K::Char('.') => self.palette = None,
            K::Enter | K::Char(_) => {
                let k = if key == K::Enter {
                    K::Char(ROUTES[i].0)
                } else {
                    key
                };
                if ROUTES.iter().any(|(c, _)| k == K::Char(*c)) {
                    self.palette = None;
                    if k == K::Char('l') {
                        self.go(Tab::Page);
                        if self.shelf.cursor.is_none() {
                            self.page_key(k);
                        }
                    } else {
                        self.key(k);
                    }
                }
            }
            _ => {}
        }
    }

    pub(super) fn palette_view(&mut self, f: &mut Frame, area: Rect, i: usize) {
        let roomy = area.height >= 15;
        let pane = area.inner(Margin::new(
            area.width.saturating_sub(58) / 2,
            area.height.saturating_sub(if roomy { 15 } else { 13 }) / 2,
        ));
        self.windows.push((pane, color(SURFACE)));
        fill(f, pane, SURFACE_STRONG);
        let block = Block::bordered()
            .border_type(ratatui::widgets::BorderType::Rounded)
            .border_style(ink(BORDER_DIM));
        let inner = block.inner(pane);
        f.render_widget(block, pane);
        line(f, row(inner, 0), "  ✦  Go to", strong());
        let height = inner.height.saturating_sub(if roomy { 6 } else { 4 }) as usize;
        let top = i
            .saturating_sub(height / 2)
            .min(ROUTES.len().saturating_sub(height));
        for (at, (n, (k, text))) in ROUTES.iter().enumerate().skip(top).take(height).enumerate() {
            let card = roomy && i == n;
            let y = inner.y + at as u16 + 2 + if roomy && n > i { 2 } else { 0 };
            let hit = Rect::new(inner.x + 1, y, inner.width - 2, if card { 3 } else { 1 });
            if card {
                Self::selection_card(&mut self.windows, f, hit);
            }
            let r = hit.inner(Margin::new(1, u16::from(card)));
            let mark = if i == n { "›" } else { " " };
            line(
                f,
                r,
                format!(" {mark} {}   {text}", k.to_ascii_uppercase()),
                if i == n { selected() } else { ink(TEXT) },
            );
            self.hits.push((hit, Hit::Key(K::Char(*k))));
        }
        line(
            f,
            row(inner, inner.height - 1),
            " ↑↓ Move  Enter Open  Esc Back",
            ink(DIM),
        );
    }
}
