//! Keep formatted blocks and their wrapped offsets for the visible record.
//! Scroll and mouse events repaint only blocks that intersect the viewport.
use super::*;
use ratatui::widgets::Wrap;

#[derive(Default)]
pub(in crate::tui::chat::browser::reader) struct Story {
    key: Option<(usize, usize, u16)>,
    blocks: Vec<BlockLine>,
    // Offsets for logical rows, independent of table and code wrapping.
    starts: Vec<usize>,
    height: usize,
}

struct BlockLine {
    top: usize,
    height: usize,
    prefix: Span<'static>,
    copies: markdown::Snippets,
    button: bool,
    text: Paragraph<'static>,
}

impl Story {
    fn push(&mut self, width: u16, prefix: &str, content: Line<'static>, background: Color) {
        let prefix = Span::styled(prefix.to_owned(), style(lav()));
        let text = Paragraph::new(content)
            .style(style(fg()).bg(background))
            .wrap(Wrap { trim: false });
        let height = text
            .line_count(width.saturating_sub(prefix.width() as u16))
            .max(1);
        self.blocks.push(BlockLine {
            top: self.height,
            height,
            prefix,
            copies: vec![],
            button: false,
            text,
        });
        self.height += height;
    }

    fn format(width: u16, item: &Item, related: &str) -> Self {
        let mut story = Self::default();
        let mut push = |prefix: &str, line: Line<'static>, color| {
            story.starts.push(story.height);
            story.push(width, prefix, line, color);
        };
        push(
            "",
            Line::styled(item.title.clone(), style(fg()).bold()),
            bg(),
        );
        for line in item.meta.lines() {
            push("", Line::styled(line.to_owned(), style(dim())), bg());
        }
        if !related.is_empty() {
            push(
                "g  ",
                Line::styled(format!("Related  {related}"), style(lav())),
                bg(),
            );
        }
        let mut blank = true;
        let lines = item.body.lines().collect::<Vec<_>>();
        let index = markdown::Index::new(&lines);
        for (i, &raw) in lines.iter().enumerate() {
            story.starts.push(story.height);
            let t = raw.trim_start();
            if let Some(rendered) = index.row(i, raw, width as usize) {
                if blank {
                    story.push(width, "", Line::default(), bg());
                }
                blank = false;
                for line in rendered.lines {
                    let ground = line.style.bg.unwrap_or_else(bg);
                    story.push(width, "", line, ground);
                    let block = story.blocks.last_mut().unwrap();
                    block.copies = rendered.copies.clone();
                    block.button = rendered.button;
                }
                continue;
            }
            if t.is_empty() {
                blank = true;
                continue;
            }
            if blank {
                story.push(width, "", Line::default(), bg());
                blank = false;
            }
            let heading = t.trim_start_matches('#');
            let (prefix, body, ink) = if heading.len() < t.len() && heading.starts_with(' ') {
                ("", heading.trim(), style(ring()).bold())
            } else if let Some(body) = t.strip_prefix("> ") {
                ("│ ", body, style(dim()).italic())
            } else if let Some(body) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
                if let Some(text) = body.strip_prefix("[ ] ") {
                    ("☐ ", text, style(fg()))
                } else if let Some(text) = body
                    .strip_prefix("[x] ")
                    .or_else(|| body.strip_prefix("[X] "))
                {
                    ("✓ ", text, style(fg()))
                } else {
                    ("• ", body, style(fg()))
                }
            } else {
                ("", t, style(fg()))
            };
            let mut copies = vec![];
            let line = markdown::inline(body, ink, &mut copies);
            story.push(width, prefix, line, bg());
            story.blocks.last_mut().unwrap().copies = copies;
        }
        story.starts.push(story.height);
        story
    }

    fn reflow(&self, scroll: usize, new: &Self) -> usize {
        let end = self.starts.partition_point(|&top| top <= scroll);
        if end == 0 || end >= self.starts.len() || end >= new.starts.len() {
            return scroll;
        }
        let offset = scroll - self.starts[end - 1];
        let before = self.starts[end] - self.starts[end - 1];
        let after = new.starts[end] - new.starts[end - 1];
        new.starts[end - 1] + offset * after / before
    }
}

pub(super) fn draw(f: &mut Frame, r: Rect, a: &mut Reader) {
    let tab = a.tab;
    let Some(index) = a.selected(tab) else {
        row(f, r, 1, " No matches · Esc clears filter", style(dim()));
        return;
    };
    let width = r.width.saturating_sub(4).min(100);
    let key = (tab, index, width);
    let p = &a.pane[tab];
    let at_end = p.scroll > 0
        && p.scroll == a.max_scroll
        && a.story.key.is_some_and(|(t, i, _)| t == tab && i == index);
    if a.story.key != Some(key) {
        let related = a
            .related()
            .into_iter()
            .map(|(t, i)| item_id(&a.lists[t][i]))
            .collect::<Vec<_>>()
            .join(" ");
        let old = &a.story;
        let mut new = Story::format(width, &a.lists[tab][index], &related);
        new.key = Some(key);
        // Keep the current paragraph on screen across pane changes.
        if old.key.is_some_and(|(t, i, _)| t == tab && i == index) {
            a.pane[tab].scroll = old.reflow(p.scroll, &new);
        }
        a.story = new;
    }
    let height = r.height as usize;
    a.max_scroll = a.story.height.saturating_sub(height);
    let start = if at_end {
        a.max_scroll
    } else {
        a.pane[tab].scroll.min(a.max_scroll)
    };
    a.pane[tab].scroll = start;
    let left = r.x + (r.width - width) / 2;
    let first = a
        .story
        .blocks
        .partition_point(|b| b.top + b.height <= start);
    for b in &a.story.blocks[first..] {
        if b.top >= start + height {
            break;
        }
        let y = r.y + b.top.saturating_sub(start) as u16;
        let visible = (b.top + b.height).min(start + height) - b.top.max(start);
        let indent = b.prefix.width() as u16;
        if indent > 0 && b.top >= start {
            f.render_widget(b.prefix.clone(), Rect::new(left, y, indent, 1));
        }
        let area = Rect::new(left + indent, y, width - indent, visible as u16);
        if b.top < start {
            f.render_widget(b.text.clone().scroll(((start - b.top) as u16, 0)), area);
        } else {
            f.render_widget(&b.text, area);
        }
        if !b.button && b.prefix.content != "g  " {
            for i in 0..area.height {
                let line = sub(area, i, 1);
                let mut text = String::new();
                let mut x = line.x;
                while x < line.right() {
                    let cell = f.buffer_mut()[(x, line.y)].symbol();
                    text.push_str(cell);
                    x = x.saturating_add(cell.width().max(1) as u16);
                }
                a.copy_map.markdown(r.x, line, &Line::raw(text.trim_end()));
            }
        }
        if a.prompt.is_none() && !a.help && !b.copies.is_empty() {
            let index = markdown::register(&mut a.copies, &b.copies);
            if b.button {
                markdown::button(f, area, &mut a.targets, index);
            }
        }
    }
    if let Some(distance) = std::num::NonZeroUsize::new(a.max_scroll) {
        let thumb = (height * height / a.story.height).max(1);
        let top = start * (height - thumb) / distance;
        for i in 0..height {
            let active = (top..top + thumb).contains(&i);
            f.render_widget(
                Span::styled(
                    if active { "┃" } else { "│" },
                    style(if active { lav() } else { edge() }),
                ),
                Rect::new(r.right() - 1, r.y + i as u16, 1, 1),
            );
        }
    }
}
