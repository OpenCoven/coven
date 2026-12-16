use super::*;
use coven_workspace::page::Purpose;

impl Browser {
    pub(super) fn review_panel(&mut self, f: &mut Frame, area: Rect) {
        let review = self.review.as_ref().unwrap();
        let clip = review.excerpt.clone();
        let purpose = review.purpose;
        let read_only = self.tab() == Tab::Page;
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
        line(
            f,
            title,
            if read_only {
                "  ◆  Original GitHub excerpt"
            } else {
                "  ◆  Review before sending"
            },
            strong(),
        );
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
        if read_only {
            line(
                f,
                choices,
                format!("  {} · captured snapshot", purpose.label()),
                ink(ACCENT),
            );
        } else {
            let labels: &[(char, &str)] = if pane.width >= 48 {
                &[
                    ('1', "1 Overview"),
                    ('2', "2 Onboarding"),
                    ('3', "3 Explain"),
                ]
            } else {
                &[('1', "1 Repo"), ('2', "2 Tasks"), ('3', "3 File")]
            };
            self.buttons(
                f,
                choices,
                labels,
                Some(match purpose {
                    Purpose::Overview => '1',
                    Purpose::Checklist => '2',
                    Purpose::Explain => '3',
                }),
            );
        }
        fill(f, body, SURFACE);
        self.text(f, body.inner(Margin::new(1, 0)), clip.text());
        if read_only {
            self.buttons(f, prompt, &[('s', "S Return to source")], Some('s'));
        } else {
            let buttons: &[(char, &str)] = if !cfg!(feature = "local-layout") {
                &[('c', "C Offline plan")]
            } else if pane.width < 43 {
                &[('c', "C Plan"), ('y', "Y Send locally")]
            } else {
                &[('c', "C Offline plan"), ('y', "Y Send to local model")]
            };
            self.buttons(f, prompt, buttons, Some('c'));
        }
        let hint = if self.notice.is_empty() {
            " ↑↓ Read · Esc Back"
        } else {
            &self.notice
        };
        line(f, status, hint, ink(DIM));
    }
}
