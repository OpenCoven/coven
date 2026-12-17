//! Reflow the article by terminal cell width. Selection, history and pins
//! always refer to the source block, independently of its on-screen lines.
use super::*;
use coven_workspace::reader::{BlockKind as Part, Item};

struct ReadingLine {
    id: usize,
    marker: &'static str,
    first: bool,
    text: String,
    style: Style,
}

impl ReadingLine {
    fn content(&self, focus: usize) -> Line<'_> {
        let mut style = self.style;
        if self.id == focus {
            style = style.bg(color(SCROLL_TRACK));
        }
        Line::from(vec![
            Span::styled(
                if self.first && self.id == focus {
                    "› "
                } else {
                    "  "
                },
                strong(),
            ),
            Span::styled(self.marker, ink(ACCENT)),
            Span::raw(self.text.as_str()),
        ])
        .style(style)
    }
}

// Keep exactly one bounded layout. Compare actual blocks so revisiting a URL
// with changed content, stepping through pins and resizing cannot reuse stale text.
#[derive(Default)]
pub(in crate::tui::chat::browser) struct DocumentLayout {
    width: usize,
    source: Vec<Item>,
    lines: Vec<Option<ReadingLine>>,
    ranges: Vec<std::ops::Range<usize>>,
}

impl DocumentLayout {
    pub(super) fn preview(&mut self, f: &mut Frame, area: Rect, items: &[Item]) {
        self.reflow(items, area.width as usize);
        for (n, entry) in self.lines.iter().take(area.height as usize).enumerate() {
            if let Some(entry) = entry {
                f.render_widget(entry.content(usize::MAX), row(area, n as u16));
            }
        }
    }
    fn reflow(&mut self, items: &[Item], width: usize) {
        if self.width == width && self.source == items {
            return;
        }
        self.width = width;
        self.source = items.to_vec();
        self.lines.clear();
        self.ranges.clear();
        let out = &mut self.lines;
        use Part::*;
        for (id, item) in items.iter().enumerate() {
            let linked = item.link.is_some();
            let prev = id.checked_sub(1).map(|i| &items[i]);
            let join = prev.is_some_and(|p| {
                matches!(p.kind, Label | Heading(_))
                    || item.kind == Continuation
                    || (matches!(item.kind, Code | TableRow | Bullet) && p.kind == item.kind)
                    || (linked && item.kind == Paragraph)
            });
            if id > 0 && !join {
                out.push(None);
            }
            let start = out.len();
            let tint = match item.kind {
                Heading(1) => ink(PRIMARY).add_modifier(Modifier::BOLD),
                Heading(_) => strong(),
                Label => ink(DIM).add_modifier(Modifier::BOLD),
                Code => ink(PRIMARY).bg(color(SURFACE_STRONG)),
                Quote => ink(DIM).add_modifier(Modifier::ITALIC),
                _ if linked => ink(ACCENT),
                _ => ink(TEXT),
            };
            let marker = match item.kind {
                _ if linked => "↗ ",
                Heading(1) => "◆ ",
                Heading(_) => "§ ",
                Bullet => "• ",
                Quote | Code => "│ ",
                _ => "  ",
            };
            let mut first = true;
            let card = (item.kind == Card)
                .then(|| item.text.split_once(" — "))
                .flatten();
            let (leading, detail) = card.map_or((item.text.as_str(), None), |(title, body)| {
                (title, Some(body))
            });
            let (detail, meta) = detail.map_or((None, None), |s| {
                s.split_once(" · ")
                    .map_or((Some(s), None), |(d, m)| (Some(d), Some(m)))
            });
            for (text, style) in
                std::iter::once((leading, if card.is_some() { strong() } else { tint }))
                    .chain(detail.map(|s| (s, ink(TEXT))))
                    .chain(meta.map(|s| (s, ink(DIM))))
            {
                for wrap in textwrap::wrap(
                    text,
                    textwrap::Options::new(width - 4)
                        .wrap_algorithm(textwrap::WrapAlgorithm::FirstFit),
                ) {
                    out.push(Some(ReadingLine {
                        id,
                        first,
                        marker: if first { marker } else { "  " },
                        text: wrap.into_owned(),
                        style,
                    }));
                    first = false;
                }
            }
            self.ranges.push(start..out.len());
        }
    }
}

impl Browser {
    pub(super) fn document(&mut self, f: &mut Frame, body: Rect) {
        let reader = if self.tab() == Tab::GitHub {
            self.github.reader()
        } else {
            &self.reader
        };
        let items = reader.items();
        let focus = reader.index();
        let headings: Vec<_> = items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| matches!(item.kind, Part::Heading(_)).then_some(i))
            .collect();
        let sidebar = body.width >= 103
            && body.height >= 14
            && (!headings.is_empty() || items.iter().any(|i| i.link.is_some()));
        let body = body.inner(Margin::new(
            body.width.saturating_sub(if sidebar { 142 } else { 96 }) / 2,
            0,
        ));
        let (main, aside) = if sidebar {
            let width = (body.width / 3).clamp(30, 40);
            (
                Rect::new(body.x, body.y, body.width - width - 3, body.height),
                Some(Rect::new(body.right() - width, body.y, width, body.height)),
            )
        } else {
            (body, None)
        };
        let start = if main.height >= 14 { 2 } else { 1 };
        let room = (main.height - start) as usize;
        self.document_layout.reflow(items, main.width as usize);
        let lines = &self.document_layout.lines;
        let range = &self.document_layout.ranges[focus];
        let first = range.start;
        let count = range.len();
        self.scroll = self.scroll.min(count.saturating_sub(room) as u16);
        let last = first + count;
        let max = lines.len().saturating_sub(room);
        let pad = (room / 5).min(4);
        if count >= room {
            self.doc_top = first + self.scroll as usize;
        } else if matches!(items[focus].kind, Part::Heading(_)) {
            self.doc_top = first.saturating_sub(1);
        } else if first < self.doc_top + pad || first >= self.doc_top + room {
            self.doc_top = first.saturating_sub(pad);
        } else if last + pad > self.doc_top + room {
            self.doc_top = (last + pad).saturating_sub(room).min(first);
        }
        self.doc_top = self.doc_top.min(max);
        let progress = if max == 0 || self.doc_top == max {
            100
        } else {
            100 * self.doc_top / max
        };
        let suffix = format!(" {progress:>3}% ");
        let mut title = row(main, 0);
        title.width -= suffix.len() as u16;
        line(f, title, reader.origin(), ink(DIM));
        line(
            f,
            Rect::new(title.right(), title.y, suffix.len() as u16, 1),
            suffix,
            ink(PRIMARY)
                .add_modifier(Modifier::BOLD)
                .bg(color(SCROLL_TRACK)),
        );
        if start == 2 {
            let filled = main.width as usize * progress / 100;
            f.render_widget(
                Line::from(vec![
                    Span::styled("━".repeat(filled), ink(ACCENT)),
                    Span::styled("─".repeat(main.width as usize - filled), ink(BORDER_DIM)),
                ]),
                row(main, 1),
            );
        }
        for (y, entry) in lines.iter().skip(self.doc_top).take(room).enumerate() {
            if let Some(entry) = entry {
                let rect = row(main, start + y as u16);
                let content = entry.content(focus);
                f.buffer_mut().set_style(rect, content.style);
                f.render_widget(content, rect);
                self.hits.push((rect, Hit::Row(entry.id)));
            }
        }
        if let Some(aside) = aside {
            fill(f, aside, SURFACE_STRONG);
            let side = aside.inner(Margin::new(1, 1));
            let mut y = 0;
            let current = headings.partition_point(|&i| i <= focus).saturating_sub(1);
            let end = headings.get(current + 1).copied().unwrap_or(items.len());
            let from = headings.get(current).copied().unwrap_or(0).min(focus);
            let links: Vec<_> = (from..end).filter(|&i| items[i].link.is_some()).collect();
            for (caption, ids, active) in [
                ("ON THIS PAGE", &headings, headings.get(current).copied()),
                ("SECTION LINKS", &links, Some(focus)),
            ] {
                if ids.is_empty() || y + 3 >= side.height {
                    continue;
                }
                line(f, row(side, y), format!("  {caption}"), strong());
                y += 2;
                let selected_index = ids.iter().position(|i| Some(*i) == active).unwrap_or(0);
                let limit = ((side.height - y) as usize / 2).max(1);
                let top = selected_index
                    .saturating_sub(limit / 3)
                    .min(ids.len().saturating_sub(limit));
                for &id in ids.iter().skip(top) {
                    let item = &items[id];
                    let text = item
                        .text
                        .split_once(" — ")
                        .map_or(item.text.as_str(), |(s, _)| s);
                    let selected = Some(id) == active;
                    let prefix = if selected {
                        "› "
                    } else if item.link.is_some() {
                        "↗ "
                    } else {
                        "  "
                    };
                    for (j, part) in textwrap::wrap(text, side.width as usize - 2)
                        .into_iter()
                        .take(2)
                        .enumerate()
                    {
                        if y >= side.height {
                            break;
                        }
                        let target = row(side, y);
                        line(
                            f,
                            target,
                            format!("{}{part}", if j == 0 { prefix } else { "  " }),
                            if selected {
                                ink(PRIMARY)
                                    .add_modifier(Modifier::BOLD)
                                    .bg(color(SCROLL_TRACK))
                            } else {
                                ink(DIM)
                            },
                        );
                        self.hits.push((target, Hit::Row(id)));
                        y += 1;
                    }
                    if y >= side.height {
                        break;
                    }
                }
                y += 2;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuse_wraps_across_focus_changes_but_refresh_content_and_width() {
        let mut layout = DocumentLayout::default();
        let mut items = [Item {
            kind: Part::Paragraph,
            text: "A long line that needs wrapping in narrow panes.".into(),
            link: None,
        }];
        layout.reflow(&items, 80);
        let first = layout.lines[0].as_ref().unwrap().text.as_ptr();
        layout.reflow(&items, 80);
        let row = layout.lines[0].as_ref().unwrap();
        assert_eq!(row.text.as_ptr(), first);
        assert_ne!(row.content(0).to_string(), row.content(1).to_string());
        layout.reflow(&items, 30);
        assert!(layout.ranges[0].len() > 1);
        items[0].text = "Changed".into();
        layout.reflow(&items, 30);
        assert_eq!(layout.ranges.len(), 1);
        assert_eq!(layout.ranges[0], 0..1);
        assert_eq!(layout.lines[0].as_ref().unwrap().text, "Changed");
    }

    #[test]
    fn narrow_prose_preserves_every_word_and_row_target() {
        let text =
            "One paragraph with words that continue far beyond the edge of a narrow pane. 東京";
        let items = [Item {
            kind: Part::Paragraph,
            text: text.into(),
            link: None,
        }];
        let mut layout = DocumentLayout::default();
        layout.reflow(&items, 30);
        let wrapped = layout.lines;
        assert!(wrapped.len() > 2);
        let mut words = Vec::new();
        for row in wrapped.into_iter().flatten() {
            assert_eq!(row.id, 0);
            assert!(row.content(0).width() <= 30);
            words.push(row.text);
        }
        assert_eq!(words.join(" "), text);
    }

    #[test]
    fn code_lines_and_headings_keep_their_own_layout() {
        let items = [
            (Part::Heading(1), "Setup"),
            (Part::Code, "coven doctor"),
            (Part::Code, "  check"),
            (Part::Heading(2), "Next"),
        ]
        .map(|(kind, text)| Item {
            kind,
            text: text.into(),
            link: None,
        });
        let mut layout = DocumentLayout::default();
        layout.reflow(&items, 72);
        let wrapped = layout.lines;
        assert_eq!(wrapped.len(), 5);
        assert!(wrapped[1]
            .as_ref()
            .unwrap()
            .content(1)
            .to_string()
            .starts_with("› │ coven doctor"));
        assert!(wrapped[2]
            .as_ref()
            .unwrap()
            .content(1)
            .to_string()
            .ends_with("│   check"));
        assert!(wrapped[3].is_none());
    }
}
