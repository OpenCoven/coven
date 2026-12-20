//! The four views of one session share the Sessions navigation and inspector.
use super::*;
use crate::theme::collections as palette;
use ratatui::widgets::BorderType;

impl Tab {
    pub(in crate::tui::chat::browser) fn review_heading(self) -> &'static str {
        match self {
            Tab::Changes => "File changes",
            Tab::Activity => "Timeline · newest first",
            Tab::Evidence => "Evidence log",
            _ => "Session review",
        }
    }
}

impl Browser {
    pub(super) fn record(&mut self, f: &mut Frame, active: bool, can_ask: bool) {
        let area = f.area();
        f.buffer_mut()
            .set_style(area, Style::new().bg(palette::BG).fg(palette::INK));
        // One shared inset keeps headings, details, tabs and pointer targets
        // aligned without reintroducing a maximum reading width.
        let area = area.inner(Margin::new(
            collections::gutter(area.width),
            u16::from(area.height >= 30),
        ));
        let tabs = [Tab::Overview, Tab::Changes, Tab::Activity, Tab::Evidence].map(Tab::name);
        let phase = self
            .ambient
            .collection_wave(self.collections.animating() && area.height >= 19);
        let top = collections::review_header(
            f,
            area,
            &tabs,
            self.tab().index() - 1,
            phase,
            &mut self.hits,
        );
        let roomy = area.height >= 22;
        let footer_height = if area.height >= 36 {
            5
        } else if roomy {
            3
        } else {
            2
        };
        let footer = Rect::new(
            area.x,
            area.bottom() - footer_height,
            area.width,
            footer_height,
        );
        let title = if let Some(data) = self.panel.data.as_ref() {
            format!("{}  ·  {}", data.summary, data.title)
        } else if self.panel.busy() {
            "Reading session records…".into()
        } else {
            self.panel
                .error
                .unwrap_or("F3 Sessions · R retry")
                .to_owned()
        };
        let heading = Rect::new(area.x, top, area.width, 1);
        line(
            f,
            heading,
            project::short(&title, area.width as usize),
            Style::new().fg(palette::INK).add_modifier(Modifier::BOLD),
        );
        let y = top + 1 + u16::from(roomy) + u16::from(self.focus_detail && area.height >= 36);
        let body = Rect::new(
            area.x,
            y,
            area.width,
            footer.y - y - u16::from(area.height >= 30),
        );
        if !self.session_rows().is_empty() {
            self.components(f, body, self.tab().review_heading());
        } else {
            line(f, row(body, 0), self.tab().review_heading(), strong());
            if self.panel.data.is_some() {
                line(f, row(body, 1), "No entries in this section", ink(DIM));
            }
        }
        self.record_footer(f, footer, active, can_ask);
        collections::finish_review(f);
    }

    fn record_footer(&mut self, f: &mut Frame, area: Rect, active: bool, can_ask: bool) {
        let framed = area.height >= 3;
        let pad = if framed { 2 } else { 0 };
        if framed {
            self.windows.push((area, color(SURFACE)));
            f.render_widget(
                Block::bordered()
                    .border_type(BorderType::Rounded)
                    .border_style(Style::new().fg(palette::LAV)),
                area,
            );
        }
        let actions = row(area, u16::from(area.height >= 5)).inner(Margin::new(pad, 0));
        let status = row(area, area.height / 2).inner(Margin::new(pad, 0));
        if let Some(mode) = self.mode {
            line(
                f,
                actions,
                " Enter Confirm   Esc Cancel ",
                ink(DIM).bg(palette::BG),
            );
            self.input_field(f, status, &format!(" {} › ", mode.label()));
            return;
        }
        if self.busy() {
            let task = if self.checkout.pending.is_some() {
                "Reading local source"
            } else {
                "Reading session"
            };
            line(f, status, format!("{task}…  Esc Cancel"), strong());
            return;
        }
        let primary = self.primary_actions(can_ask);
        let mut x = actions.x;
        let mut button = |key: K, text: &str| {
            let (cap, label) = text.split_once(' ').unwrap_or((text, ""));
            let width = text.width() as u16 + 2;
            if x + width > actions.right() {
                return;
            }
            let r = Rect::new(x, actions.y, width, 1);
            let n = cap.width() as u16 + 2;
            line(
                f,
                Rect::new(x, actions.y, n, 1),
                format!(" {cap} "),
                Style::new()
                    .fg(palette::INK)
                    .bg(palette::SELECT)
                    .add_modifier(Modifier::BOLD),
            );
            line(
                f,
                Rect::new(x + n, actions.y, width - n, 1),
                format!(" {label}"),
                Style::new().fg(palette::DIM).bg(palette::BG),
            );
            self.hits.push((r, Hit::Key(key)));
            x += width + 2;
        };
        for &(key, label) in primary {
            button(if key == '\n' { K::Enter } else { K::Char(key) }, label);
        }
        if let Some(body) = self
            .detail_area
            .filter(|body| self.patch_map.managed && body.width >= codiff::MIN_SPLIT)
        {
            button(
                K::Char('v'),
                if codiff::split(body.width, self.patch_split) {
                    "V Unified"
                } else {
                    "V Split"
                },
            );
        }
        button(K::F(2), "F2 Chat");
        if !primary.iter().any(|(key, _)| *key == '7') {
            button(K::Char('7'), "7 Sessions");
        }
        let hint = if !self.notice.is_empty() {
            self.notice.as_str()
        } else if self.following() && self.panel.error.is_some() {
            "Reconnecting · R Retry"
        } else if self.panel.newer {
            "New activity · R Refresh"
        } else if self.focus_detail {
            "↑↓ Scroll   Esc Collapse"
        } else if self.following() {
            "● Following this session"
        } else if active {
            "Reply in progress · F2 Chat"
        } else {
            "↑↓ Select   Tab Switch   ← Back"
        };
        line(f, status, hint, Style::new().fg(palette::DIM));
    }
}
