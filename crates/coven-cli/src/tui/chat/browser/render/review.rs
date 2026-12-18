use super::*;

impl Browser {
    pub(super) fn review_panel(&mut self, f: &mut Frame, area: Rect) {
        let review = self.review.as_ref().unwrap();
        let clip = review.excerpt.clone();
        let purpose = review.purpose;
        let pane = area.inner(Margin::new(
            area.width.saturating_sub(106) / 2,
            u16::from(area.height >= 24),
        ));
        let [title, url, meta, choices, body, prompt, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(pane);
        fill(f, pane, SURFACE_STRONG);
        line(f, title, "  ◆  Original GitHub excerpt", strong());
        line(
            f,
            url,
            format!("  {}", project::short(&clip.url, pane.width as usize - 4)),
            ink(TEXT),
        );
        line(
            f,
            meta,
            format!("  {} · {} bytes · untrusted", clip.label, clip.text().len()),
            ink(DIM),
        );
        line(
            f,
            choices,
            format!("  {} · captured snapshot", purpose.label()),
            ink(ACCENT),
        );
        fill(f, body, SURFACE);
        self.text(f, body.inner(Margin::new(1, 0)), clip.text());
        self.buttons(f, prompt, &[('s', "S Return to source")], Some('s'));
        let hint = if self.notice.is_empty() {
            " ↑↓ Read · Esc Back"
        } else {
            &self.notice
        };
        line(f, status, hint, ink(DIM));
    }
}
