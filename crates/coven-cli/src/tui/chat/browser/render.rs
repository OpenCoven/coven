mod checkout;
mod components;
mod document;
mod palette;
mod project;
mod review;
mod shelf;
mod source;
use super::*;
use crate::theme::{
    ratatui_color as color, ratatui_style as ink, BORDER_DIM, DANGER, PRIMARY,
    PRIMARY_STRONG as ACCENT, SCROLL_TRACK, SUCCESS, SURFACE, SURFACE_STRONG, TEXT,
    TEXT_DIM as DIM,
};
pub(super) use components::ComponentLayout;
pub(super) use document::DocumentLayout;
use ratatui::{
    layout::{Constraint, Layout, Margin},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Sparkline, Wrap},
    Frame,
};
use unicode_width::UnicodeWidthStr;

fn strong() -> Style {
    ink(ACCENT).add_modifier(Modifier::BOLD)
}
fn line(f: &mut Frame, rect: Rect, text: impl Into<String>, style: Style) {
    let text = text.into();
    if rect.height == 1 && !text.contains('\n') {
        f.buffer_mut().set_style(rect, style);
        f.buffer_mut()
            .set_stringn(rect.x, rect.y, text, rect.width as usize, style);
    } else {
        f.render_widget(Paragraph::new(text).style(style), rect);
    }
}
fn row(area: Rect, offset: u16) -> Rect {
    Rect::new(
        area.x,
        area.y + offset.min(area.height),
        area.width,
        u16::from(offset < area.height),
    )
}
fn fill(f: &mut Frame, rect: Rect, surface: crate::theme::Rgb) {
    let bg = color(surface);
    if bg != ratatui::style::Color::Reset {
        f.buffer_mut().set_style(rect, Style::default().bg(bg));
    }
}
fn selected() -> Style {
    ink(TEXT)
        .bg(color(SCROLL_TRACK))
        .add_modifier(Modifier::BOLD)
}

impl Browser {
    fn buttons(&mut self, f: &mut Frame, area: Rect, items: &[(char, &str)], active: Option<char>) {
        let mut x = area.x;
        for &(key, text) in items {
            let width = text.width() as u16 + 2;
            if x + width > area.right() {
                break;
            }
            let r = Rect::new(x, area.y, width, 1);
            let style = if active == Some(key) {
                ink(SURFACE)
                    .bg(color(PRIMARY))
                    .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
            } else {
                ink(DIM)
            };
            line(f, r, format!(" {text} "), style);
            self.hits.push((r, Hit::Key(K::Char(key))));
            x += width + 1;
        }
    }

    pub(in crate::tui::chat) fn render(&mut self, f: &mut Frame, active: bool) {
        self.hits.clear();
        self.detail_area = None;
        let area = f.area();
        fill(f, area, SURFACE);
        if area.width < 32 || area.height < 12 {
            line(f, area, "Need 32×12 · Esc chat", strong());
            return;
        }
        if self.checkout.source.is_some() {
            self.local_source(f, area);
            return;
        }
        if let Some(i) = self.palette {
            self.palette_view(f, area, i);
            return;
        }
        if self.review.is_some() {
            self.review_panel(f, area);
            return;
        }
        let w = area.width;
        let tab = self.tab();
        let wide = w >= 100;
        let roomy = area.height >= 32 && !matches!(tab, Tab::Docs | Tab::GitHub);
        let [top, address, body, actions, prompt, status] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(if roomy { 3 } else { 1 }),
            Constraint::Length(1),
        ])
        .areas(area);
        fill(f, top, SURFACE_STRONG);
        fill(f, actions, SURFACE_STRONG);
        let prompt = if roomy {
            let block = Block::bordered().border_style(ink(BORDER_DIM));
            let inner = block.inner(prompt);
            f.render_widget(block, prompt);
            inner
        } else {
            prompt
        };
        line(
            f,
            top,
            " ✦ coven ·",
            ink(PRIMARY).add_modifier(Modifier::BOLD),
        );
        self.hits
            .push((Rect::new(top.x, top.y, 10, 1), Hit::Key(K::Char('.'))));
        let labels = if self.state.pos.sample {
            [
                "Git", "Run", "OS", "List", "Log", "Page", "Web", "Live", "?",
            ]
        } else {
            [
                "Git", "Info", "Diff", "Log", "Refs", "Page", "Web", "Live", "?",
            ]
        };
        let mut buttons = Vec::new();
        for (i, (_, name)) in TABS.iter().enumerate() {
            let name = if w >= 118 {
                if self.state.pos.sample && (1..=4).contains(&i) {
                    ["Release", "Compare", "Checklist", "Source"][i - 1]
                } else {
                    *name
                }
            } else if w >= 77 || (w >= 51 && i == tab.index()) {
                labels[i]
            } else {
                ""
            };
            buttons.push(if name.is_empty() {
                i.to_string()
            } else if (77..84).contains(&w) {
                format!("{i}{name}")
            } else {
                format!("{i} {name}")
            });
        }
        let refs = buttons
            .iter()
            .enumerate()
            .map(|(i, v)| ((b'0' + i as u8) as char, v.as_str()))
            .collect::<Vec<_>>();
        let mut rest = top;
        rest.x += 10;
        rest.width -= 10;
        if w < 45 {
            for i in 0..TABS.len() {
                let r = Rect::new(rest.x + i as u16 * 2, rest.y, 2, 1);
                line(
                    f,
                    r,
                    i.to_string(),
                    if i == tab.index() {
                        selected()
                    } else {
                        ink(DIM)
                    },
                );
                self.hits
                    .push((r, Hit::Key(K::Char((b'0' + i as u8) as char))));
            }
        } else {
            self.buttons(f, rest, &refs, Some((b'0' + tab.index() as u8) as char));
        }
        let provenance = match tab {
            Tab::GitHub => "PUBLIC HTML · READ ONLY",
            _ if self.following() && self.panel.error.is_some() => "RECONNECTING · R RETRY",
            _ if self.following() => "● LIVE · DAEMON",
            _ if self.live_tab() && self.panel.newer => "NEW ACTIVITY · R REFRESH",
            _ if self.live_tab() => "DAEMON · SNAPSHOT",
            Tab::Overview | Tab::Changes | Tab::Evidence | Tab::Activity => "SAMPLE · run #482",
            Tab::Page if self.shelf.cursor.is_some() => "PROJECT LIBRARY",
            Tab::Page if self.state.generated.is_none() => "LOCAL",
            Tab::Page if self.state.generated.as_ref().is_some_and(|d| d.imported) => {
                "CHAT · unverified"
            }
            Tab::Page if self.source().is_some_and(|s| s.offline) => "OFFLINE · unverified",
            Tab::Page => "LOCAL · unverified",
            Tab::Docs => "READ ONLY",
            Tab::Sessions => "DAEMON · snapshot",
            Tab::Help => "CONTROLS",
        };
        let saved = if tab == Tab::Page
            && self.shelf.cursor.is_none()
            && self
                .state
                .generated
                .as_ref()
                .is_some_and(|d| self.shelf.saved(d.id))
        {
            " · SAVED SNAPSHOT"
        } else {
            ""
        };
        let path = format!("coven://{}", tab.name().to_ascii_lowercase());
        line(
            f,
            address,
            format!(" {path}  ·  {provenance}{saved}"),
            ink(DIM).bg(color(SURFACE)),
        );
        let body = body.inner(Margin::new(
            if wide { 3 } else { 1 },
            u16::from(area.height >= 29),
        ));
        if let Some(i) = self.shelf.cursor {
            self.library_pages(f, body, i);
        } else if self.live_tab() {
            self.session_content(f, body);
        } else if tab == Tab::GitHub {
            self.project(f, body);
        } else if tab == Tab::Docs && !self.reader.items().is_empty() {
            self.document(f, body);
        } else if tab == Tab::Help {
            self.text(f,body,"Terminal browser\n\n. or click coven to open the command palette\nF3 current review · 7 sessions · Enter inspect · R refresh\n1 overview · 2 changes · 3 activity · 4 evidence\nEnter inspect · C command event · A result event or bound receipt\nS local source · F draft for selected line in the original chat\nT checklist · A locate task evidence · S return to review\nI import reviewed reply\nN / P next / previous file · [ ] hunks · D Ward proposal ID\nTab / Shift+Tab   cycle pages · 0–8 open a tab · 9 sample\nGitHub · O Organization/Repo or GitHub tree/blob URL · V branch · T reload\n/ filter files · R README · F find · : line · ← files · → content\nA mark range start · move · X review · C offline plan · Y send to local model · S return from page\nBackspace parent · [ ] history · W web · P bookmark · B library\n↑ ↓ select · Enter open / toggle · ← → history\n< > scroll details · PgUp / PgDn move faster\nP bookmark view · B cycle saved views · U undo\n/ filter sample: show blockers, show Linux, show passed\nF blockers · A all · C compare · H chart · T checklist\nL pages · P save · M rename · Z forget · [ ] switch pages\nI import the latest chat list or versioned layout\nG generate a page · E revise · unchanged items keep checks\nO open coven://overview or an approved HTTPS address\nDocs: D Coven docs · L next link · N next section · Enter follow · [ ] history · F find · P pin · B pins\nR refresh daemon sessions · no data sent to AI\nF2 / Esc chat · Ctrl+C stop · Ctrl+D exit\n\nG generates · E revises · GitHub X reviews a selection · Y sends it locally.\nP saves a page including its source snapshot. Z then type forget to remove it.\nGenerated text is unverified. Checking a box runs nothing.");
        } else {
            self.content(f, body)
        }
        let items: &[(char, &str)] = match tab {
            Tab::Changes if self.live_tab() => &[
                ('s', "S Source"),
                ('n', "N File"),
                ('p', "P Prev"),
                ('[', "[ Hunk"),
                (']', "] Hunk"),
                if self.write_receipt().is_some() {
                    ('a', "A Receipt")
                } else {
                    ('a', "A Event")
                },
                ('f', "F Draft"),
                ('d', "D Decision"),
                ('r', "R Refresh"),
                ('7', "7 Sessions"),
            ],
            _ if self.current_run().is_some() => &[
                ('a', "A Result"),
                ('c', "C Command"),
                ('s', "S Source"),
                ('f', "F Draft"),
                ('t', "T Checklist"),
                ('r', "R Refresh"),
            ],
            _ if self.live_tab() => &[
                ('1', "1 Overview"),
                ('2', "2 Changes"),
                ('3', "3 Activity"),
                ('4', "4 Evidence"),
                ('f', "F Draft"),
                ('r', "R Refresh"),
                ('7', "7 Sessions"),
            ],
            Tab::GitHub if self.project_view.library_index.is_some() => {
                &[('b', "B Close"), ('o', "O Open")]
            }
            Tab::GitHub if self.github.failed() => &[
                ('t', "T Retry"),
                ('w', "W Browser"),
                ('o', "O Open"),
                ('[', "[ Back"),
            ],
            Tab::GitHub if self.github.current().is_none() => &[
                ('o', "O Open"),
                ('b', "B Library"),
                ('7', "7 Sessions"),
                ('l', "L Pages"),
                ('.', "· Go to"),
                ('w', "W Browser"),
                ('?', "? Help"),
            ],
            Tab::GitHub if self.github.directory() => &[
                ('x', "X Create"),
                ('o', "O Repo"),
                ('/', "/ Filter"),
                ('r', "R README"),
                ('v', "V Branch"),
                ('p', "P Save"),
                ('b', "B Library"),
                ('w', "W Web"),
                ('f', "F Find"),
                ('?', "? Help"),
            ],
            Tab::GitHub => &[
                ('x', "X Create"),
                ('f', "F Find"),
                if self.github.numbered() {
                    (':', ": Line")
                } else {
                    ('[', "[ Back")
                },
                ('p', "P Save"),
                ('b', "B Library"),
                ('w', "W Web"),
                ('o', "O Open"),
                ('v', "V Branch"),
                ('?', "? Help"),
            ],
            Tab::Docs => &[
                ('d', "D Coven"),
                ('o', "O Open"),
                ('f', "F Find"),
                ('l', "L Link"),
                ('n', "N Section"),
                ('p', "P Pin"),
                ('b', "B Pins"),
                ('[', "[ Back"),
                (']', "] Next"),
            ],
            Tab::Page if self.shelf.cursor.is_some() => &[
                ('l', "L Close"),
                ('g', "G New"),
                ('i', "I Reply"),
                ('?', "? Help"),
            ],
            Tab::Page
                if self
                    .state
                    .generated
                    .as_ref()
                    .is_some_and(|d| d.checklist.is_some()) =>
            {
                &[
                    ('a', "A Evidence"),
                    ('s', "S Review"),
                    ('p', "P Save"),
                    ('l', "L Pages"),
                ]
            }
            Tab::Page
                if self
                    .state
                    .generated
                    .as_ref()
                    .is_some_and(|d| d.origin.is_some()) =>
            {
                &[
                    ('s', "S Review"),
                    ('p', "P Save"),
                    ('l', "L Pages"),
                    ('g', "G New"),
                ]
            }
            Tab::Page if self.source().is_some() => &[
                ('p', "P Save"),
                ('l', "L Pages"),
                ('s', "S Source"),
                ('x', "X Excerpt"),
                ('e', "E Revise"),
                ('u', "U Undo"),
                ('g', "G New"),
            ],
            Tab::Page => &[
                ('l', "L Pages"),
                ('p', "P Save"),
                ('i', "I Reply"),
                ('g', "G Generate"),
                ('e', "E Revise"),
                ('u', "U Undo"),
                ('?', "Help"),
            ],
            Tab::Sessions => &[('r', "R Refresh"), ('9', "9 Sample"), ('?', "? Help")],
            _ => &[
                ('f', "F Blockers"),
                ('c', "C Compare"),
                ('t', "T Checklist"),
                ('a', "A All"),
                ('h', "H Chart"),
                ('u', "U Undo"),
                ('o', "O Open"),
            ],
        };
        self.buttons(f, actions, items, None);
        if let Some(mode) = self.mode {
            let prefix = format!(" {} › ", mode.label());
            let mut tail = self.input.as_str();
            while prefix.width() + tail.width() >= prompt.width as usize {
                tail = &tail[tail.chars().next().unwrap().len_utf8()..]
            }
            line(
                f,
                prompt,
                format!("{prefix}{tail}"),
                strong().bg(color(SURFACE_STRONG)),
            );
            f.set_cursor_position((prompt.x + (prefix.width() + tail.width()) as u16, prompt.y));
        } else {
            let tip = if self.job.is_some() {
                " Generating locally…  Esc cancel"
            } else if self.checkout.pending.is_some() {
                "Reading local source… · Esc cancel"
            } else if self.panel.busy() {
                " Reading session…  Esc cancel"
            } else if self.github.reader().busy() {
                " Reading GitHub…  Esc cancel"
            } else if self.reader.busy() {
                " Reading document…  Esc cancel"
            } else {
                ""
            };
            if tip.is_empty() && tab == Tab::GitHub {
                let label = if self.project_view.library_index.is_some() {
                    " Enter opens · Delete removes · Esc closes".to_string()
                } else {
                    format!(" ↗ {}", self.project_url())
                };
                line(
                    f,
                    prompt,
                    project::short(&label, prompt.width as usize),
                    ink(ACCENT),
                );
            } else if tip.is_empty() && tab == Tab::Docs {
                let text = self
                    .reader
                    .items()
                    .get(self.reader.index())
                    .and_then(|item| item.link.as_ref())
                    .map_or_else(
                        || {
                            if self.reader.items().is_empty() {
                                " D Coven docs   Enter Ratatui".to_owned()
                            } else {
                                format!(
                                    " ¶ {} of {}   ·   {} links",
                                    self.reader.index() + 1,
                                    self.reader.items().len(),
                                    self.reader
                                        .items()
                                        .iter()
                                        .filter(|i| i.link.is_some())
                                        .count()
                                )
                            }
                        },
                        |url| format!(" ↗ {url}"),
                    );
                line(f, prompt, text, ink(ACCENT).bg(color(SURFACE)));
            } else if tip.is_empty() && tab == Tab::Page {
                if self.shelf.cursor.is_some() || self.state.generated.is_none() {
                    line(
                        f,
                        prompt,
                        " Enter Open   ·   ↑↓ Select   ·   ? Help",
                        ink(ACCENT),
                    );
                } else {
                    self.buttons(
                        f,
                        prompt,
                        &[
                            ('m', "M Rename"),
                            ('z', "Z Forget"),
                            ('[', "[ Prev"),
                            (']', "] Next"),
                            ('u', "U Undo"),
                            ('?', "? Help"),
                        ],
                        None,
                    );
                }
            } else if tip.is_empty() && (self.live_tab() || tab == Tab::Sessions) {
                line(
                    f,
                    prompt,
                    if tab == Tab::Sessions {
                        " Enter Inspect   ·   F3 Current   ·   Esc Chat"
                    } else if self.write_receipt().is_some() {
                        " S Source · [ ] Hunks · A Receipt · F Draft · N/P Files"
                    } else if self.current_run().is_some() {
                        " A Event · C Command · S Source · F Draft · T Checklist"
                    } else if tab == Tab::Changes {
                        " S Source · [ ] Hunks · A Event · F Draft · N/P Files · ? Help"
                    } else {
                        " F Draft  ·  T Checklist  ·  I Reply  ·  F3 Current  ·  7 Sessions  ·  ? Help"
                    },
                    ink(ACCENT),
                );
            } else if tip.is_empty() {
                let items: &[(char, &str)] = if w < 68 {
                    &[('g', "G Generate"), ('/', "/ Filter"), ('?', "? Help")]
                } else {
                    &[
                        ('g', "✦ G Generate"),
                        ('i', "I Chat list"),
                        ('/', "/ Filter sample"),
                        ('o', "O Open address"),
                        ('?', "? Help"),
                    ]
                };
                self.buttons(f, prompt, items, Some('g'));
            } else {
                line(f, prompt, tip, strong().bg(color(SURFACE_STRONG)));
            }
        }
        let hint = if !self.notice.is_empty() {
            &self.notice
        } else if tab == Tab::GitHub && self.anchor.is_some() {
            " Range active · X review selection · A clear"
        } else if self.focus_detail {
            " ↑↓ Scroll   Esc Collapse   . Menu"
        } else if active {
            " Active chat · Ctrl+C stops chat · F2 return"
        } else if tab == Tab::GitHub {
            if w < 64 {
                " ↑↓ Move  ⌫ Up  . Menu  Esc Chat"
            } else {
                " ↑↓ Move   Enter Open   ⌫ Parent   [ ] History   ← Files   Esc Chat   . Menu   ? Help"
            }
        } else if tab == Tab::Docs {
            if w < 64 {
                " ↑↓ Read  Enter Follow  Esc Chat"
            } else {
                " ↑↓ Read   Enter Follow   [ ] History   Home/End   Esc Chat   . Menu   ? Help"
            }
        } else if w < 64 {
            " ↑↓ Enter · <> More · Esc chat"
        } else {
            " ↑↓ Select  Enter Open  ← → History  < > Scroll  . Menu  Esc Chat  Ctrl+D Exit"
        };
        line(f, status, hint, ink(DIM));
    }
    fn text(&mut self, f: &mut Frame, area: Rect, text: &str) {
        let p = Paragraph::new(text)
            .style(ink(TEXT))
            .wrap(Wrap { trim: false });
        let max = p
            .line_count(area.width)
            .saturating_sub(area.height as usize) as u16;
        self.scroll = self.scroll.min(max);
        f.render_widget(p.scroll((self.scroll, 0)), area);
        if max > 0 {
            line(
                f,
                Rect::new(area.right() - 1, area.bottom() - 1, 1, 1),
                if self.scroll == max { "‹" } else { "›" },
                strong(),
            );
        }
    }
    fn session_content(&mut self, f: &mut Frame, area: Rect) {
        let area = area.inner(Margin::new(area.width.saturating_sub(174) / 2, 0));
        let Some(data) = self.panel.data.as_ref() else {
            line(f, row(area, 0), self.tab().name(), strong());
            let msg = if self.panel.busy() {
                "Reading session records…"
            } else {
                self.panel
                    .error
                    .unwrap_or("7 Sessions · F3 current · R retry")
            };
            line(f, row(area, 2), msg, ink(DIM));
            return;
        };
        line(
            f,
            row(area, 0),
            &data.title,
            ink(TEXT).add_modifier(Modifier::BOLD),
        );
        let section = self.tab().name();
        let offset = if area.height >= 12 {
            line(f, row(area, 1), &data.summary, ink(ACCENT));
            if area.height >= 20 {
                3
            } else {
                2
            }
        } else {
            1
        };
        let body = Rect::new(area.x, area.y + offset, area.width, area.height - offset);
        self.components(f, body, section);
    }
    fn content(&mut self, f: &mut Frame, body: Rect) {
        let tab = self.tab();
        let i = self.state.pos.index;
        let title = match tab {
            Tab::Overview => "Release review".into(),
            Tab::Changes => "Platform comparison".into(),
            Tab::Activity => format!(
                "Follow-up checklist   {}/{} done",
                self.state
                    .tasks
                    .iter()
                    .filter(|&&j| self.state.checked[j])
                    .count(),
                self.state.tasks.len()
            ),
            Tab::Evidence => "Source logs · Enter adds a task".into(),
            Tab::Page => self
                .state
                .generated
                .as_ref()
                .map_or_else(|| "Create a page".into(), |d| d.page.title.clone()),
            Tab::Docs => "Document reader".into(),
            Tab::Sessions => format!("Daemon sessions · {} shown", self.sessions.len()),
            Tab::GitHub | Tab::Help => return,
        };
        line(
            f,
            row(body, 0),
            title,
            ink(TEXT).add_modifier(Modifier::BOLD),
        );
        let mut offset = if body.height >= 22 { 2 } else { 1 };
        if let Some(source) = self.source().filter(|_| tab == Tab::Page) {
            let path = source.excerpt.url.trim_start_matches("https://github.com/");
            let r = row(body, 1);
            line(
                f,
                r,
                format!(" ↗ {}", project::short(path, body.width as usize - 4)),
                ink(ACCENT),
            );
            self.hits.push((r, Hit::Key(K::Char('s'))));
            offset = if body.height >= 16 { 3 } else { 2 };
        }
        if tab == Tab::Overview && self.state.chart && body.height >= 12 {
            let h = if body.height >= 20 { 6 } else { 3 };
            let r = Rect::new(body.x, body.y + offset, body.width, h);
            let [left, right] = Layout::horizontal([
                Constraint::Length(if body.width < 60 { 15 } else { 24 }),
                Constraint::Min(1),
            ])
            .areas(r);
            line(f, row(left, 0), "6 / 8 passed", ink(SUCCESS));
            line(f, row(left, 1), "2 failed", ink(DANGER));
            f.render_widget(
                Line::from(vec![
                    Span::styled("▰▰▰▰▰▰", ink(SUCCESS)),
                    Span::styled("▰▰", ink(DANGER)),
                ]),
                row(left, 2),
            );
            line(
                f,
                row(right, 0),
                if right.width >= 30 {
                    "Run duration · 32 runs · 6m 42s"
                } else {
                    "Duration · 6m42"
                },
                ink(DIM),
            );
            let plot = Rect::new(right.x, right.y + 1, right.width, h - 1);
            let width = plot.width as usize;
            let values = (0..width)
                .map(|x| {
                    let bucket = ((x + 1) * 32 - 1) / width;
                    if width >= 64 && x + 1 < width && (x + 1) * 32 / width != x * 32 / width {
                        0
                    } else {
                        sample::RUNS[bucket]
                    }
                })
                .collect::<Vec<_>>();
            f.render_widget(
                Sparkline::default()
                    .data(&values)
                    .max(465)
                    .style(ink(ACCENT)),
                plot,
            );
            offset += h + u16::from(body.height >= 20);
        } else if tab == Tab::Changes {
            for os in ["macOS", "Linux", "Windows"] {
                let count = CHECKS.iter().filter(|c| c.os == os).count();
                let pass = CHECKS.iter().filter(|c| c.os == os && c.passed).count();
                let blocks = 12 * pass / count;
                line(
                    f,
                    row(body, offset),
                    format!(
                        "{os:<8} {}{} {pass}/{count}",
                        "█".repeat(blocks),
                        "░".repeat(12 - blocks)
                    ),
                    ink(if pass == count { SUCCESS } else { ACCENT }),
                );
                offset += 1;
            }
        }
        let ids = self.ids();
        let focus = i;
        let subtitle = match tab {
            Tab::Overview | Tab::Changes => format!(
                "{} check{} · {} · {}",
                ids.len(),
                if ids.len() == 1 { "" } else { "s" },
                self.state.pos.os.unwrap_or("All systems"),
                match self.state.pos.filter {
                    Some(true) => "Passed",
                    Some(false) => "Failed",
                    None => "All",
                }
            ),
            Tab::Activity => "Space toggles · sample results stay unchanged".into(),
            Tab::Docs => "Enter follows links · [ ] history".into(),
            Tab::Page
                if self
                    .state
                    .generated
                    .as_ref()
                    .is_some_and(|d| d.origin.is_some()) =>
            {
                "S Review · local notes only".into()
            }
            Tab::Page if self.source().is_some() => {
                let source = self.source().unwrap();
                format!(
                    "S Source · {} · {}",
                    source.purpose.label(),
                    source.excerpt.label
                )
            }
            Tab::Page => "Unverified · Space toggles tasks".into(),
            _ => "↑↓ Select · < > Scroll details".into(),
        };
        let rest = Rect::new(body.x, body.y + offset, body.width, body.height - offset);
        if ids.is_empty() {
            let info = match tab {
                Tab::Page => "L opens project pages. I imports a completed reply. G generates locally.\n\nTry: Build a packing checklist for a weekend in Kyoto.\n\nThe optional local model can combine notes, checkboxes and percentage bars. E revises the result.",
                Tab::Sessions => "No session records. R refreshes the snapshot.\nEsc returns to chat.",
                Tab::Docs => "D opens https://docs.opencoven.ai/docs\nEnter opens https://ratatui.rs/\nO opens an approved public document, e.g. https://docs.rs/ratatui/\n\nText and links only. Documents stay out of prompts.",
                _ => "No matching checks. Press A to show all."
            };
            self.text(f, rest, info);
            return;
        }
        if matches!(tab, Tab::Page | Tab::Sessions) {
            self.components(f, rest, &subtitle);
            return;
        }
        let (list, info) = if body.width >= 98 {
            let [a, b] =
                Layout::horizontal([Constraint::Percentage(56), Constraint::Min(1)]).areas(rest);
            (a, b)
        } else {
            let [a, b] = Layout::vertical([
                Constraint::Min(2),
                Constraint::Length((rest.height / 2).clamp(2, 6)),
            ])
            .areas(rest);
            (a, b)
        };
        line(f, row(list, 0), subtitle, ink(DIM));
        let stride = if list.height >= 17 && ids.len() <= 10 {
            2
        } else {
            1
        };
        let room = (list.height.saturating_sub(1) as usize).div_ceil(stride);
        let top = ids
            .iter()
            .position(|&id| id == focus)
            .unwrap_or(0)
            .saturating_add(1)
            .saturating_sub(room);
        for (j, &id) in ids.iter().skip(top).take(room).enumerate() {
            let target = row(list, (j * stride) as u16 + 1);
            let (label, tint) = match tab {
                Tab::Activity => (
                    format!(
                        "[{}] {} · {}",
                        if self.state.checked[id] { "x" } else { " " },
                        CHECKS[id].name,
                        CHECKS[id].os
                    ),
                    if self.state.checked[id] {
                        SUCCESS
                    } else {
                        TEXT
                    },
                ),
                _ => {
                    let c = &CHECKS[id];
                    let status = if c.passed { "✓ Passed" } else { "× Failed" };
                    let label = if list.width >= 51 {
                        format!("{:<20} {:<8} {:>6}  {status}", c.name, c.os, c.duration)
                    } else {
                        format!(
                            "{} {:<18} {}",
                            if c.passed { "✓" } else { "×" },
                            c.name,
                            c.os
                        )
                    };
                    (label, if c.passed { SUCCESS } else { DANGER })
                }
            };
            let (mark, style) = if id == focus {
                ("›", selected())
            } else {
                (" ", ink(tint))
            };
            line(f, target, format!("{mark} {label}"), style);
            self.hits.push((target, Hit::Row(id)));
        }
        let text = match tab {
            Tab::Activity => CHECKS[i].task.to_owned(),
            _ => {
                let c = &CHECKS[i];
                format!(
                    "{} · {} · {}\n{}\n\n{}",
                    c.name, c.os, c.duration, c.log, c.task
                )
            }
        };
        let border = if list.y == info.y {
            Borders::LEFT
        } else {
            Borders::TOP
        };
        let block = Block::default()
            .style(Style::default().bg(color(SURFACE_STRONG)))
            .borders(border)
            .border_style(ink(SCROLL_TRACK));
        let inner = block.inner(info).inner(Margin::new(1, 0));
        f.render_widget(block, info);
        self.text(f, inner, &text);
    }
}
