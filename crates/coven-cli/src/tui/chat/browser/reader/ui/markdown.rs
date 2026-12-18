//! Source-line indexed blocks, shared by repository files and review bodies.
//! Only the visible portion of a file is styled, even for large READMEs.
use super::super::Doc;
use super::*;
use std::{collections::BTreeMap, sync::Arc};

mod table;
pub(super) type Snippets = Vec<Arc<str>>;

#[derive(Default)]
pub(in crate::tui::chat::browser::reader) struct Index(BTreeMap<usize, BlockInfo>);
struct BlockInfo {
    end: usize,
    kind: Kind,
}
enum Kind {
    Fence {
        language: String,
        payload: Option<Arc<str>>,
        closed: bool,
    },
    Grid(table::Grid),
}

fn fence(t: &str) -> Option<(&str, &str)> {
    let t = t.trim_start();
    let mark = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let tail = t.trim_start_matches(mark);
    let n = t.len() - tail.len();
    (n >= 3).then_some((&t[..n], tail.trim()))
}

impl Index {
    pub(in crate::tui::chat::browser::reader) fn new(lines: &[impl AsRef<str>]) -> Self {
        let mut result = Self::default();
        let mut i = 0;
        while i < lines.len() {
            let raw = lines[i].as_ref();
            if let Some((marker, info)) = fence(raw) {
                let start = i;
                i += 1;
                while i < lines.len()
                    && !fence(lines[i].as_ref())
                        .is_some_and(|(m, t)| m.starts_with(marker) && t.is_empty())
                {
                    i += 1;
                }
                let mut text = String::new();
                for (n, l) in lines[start + 1..i].iter().enumerate() {
                    if n > 0 {
                        text.push('\n');
                    }
                    text.push_str(l.as_ref());
                }
                let payload = (!text.trim().is_empty()).then(|| Arc::from(text));
                let closed = i < lines.len();
                i += usize::from(closed);
                let language = info.split_whitespace().next().unwrap_or("code").to_owned();
                result.0.insert(
                    start,
                    BlockInfo {
                        end: i,
                        kind: Kind::Fence {
                            language,
                            payload,
                            closed,
                        },
                    },
                );
            } else if let Some((grid, len)) = table::Grid::parse(&lines[i..]) {
                result.0.insert(
                    i,
                    BlockInfo {
                        end: i + len,
                        kind: Kind::Grid(grid),
                    },
                );
                i += len;
            } else {
                i += 1;
            }
        }
        result
    }
    pub(in crate::tui::chat::browser::reader) fn is_block(&self, i: usize) -> bool {
        self.0
            .range(..=i)
            .next_back()
            .is_some_and(|(_, b)| i < b.end)
    }
    pub(super) fn row(&self, i: usize, raw: &str, width: usize) -> Option<Rendered> {
        let (&start, block) = self.0.range(..=i).next_back()?;
        if i >= block.end {
            return None;
        }
        let mut out = Rendered::default();
        match &block.kind {
            Kind::Fence {
                language,
                payload,
                closed,
            } => {
                if let Some(text) = payload {
                    out.copies.push(text.clone());
                }
                if i == start {
                    out.button = payload.is_some();
                    out.lines.push(Line::styled(
                        format!("  {}", headline(language, width.saturating_sub(10))),
                        style(lav()).bg(bar()).bold(),
                    ));
                } else if *closed && i + 1 == block.end {
                    out.lines.push(Line::styled(
                        format!("╰{}", "─".repeat(width.saturating_sub(1))),
                        style(edge()).bg(card()),
                    ));
                } else {
                    let mut rows = wrap(shade(raw), width.saturating_sub(2).max(1), false);
                    for (j, row) in rows.iter_mut().enumerate() {
                        row.spans.insert(
                            0,
                            Span::styled(if j == 0 { "│ " } else { "┊ " }, style(lav())),
                        );
                        row.style = row.style.bg(card());
                    }
                    out.lines = rows;
                }
            }
            Kind::Grid(grid) => out.lines = grid.render(i - start, raw, width, &mut out.copies),
        }
        Some(out)
    }
}

#[derive(Default)]
pub(super) struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub copies: Snippets,
    pub button: bool,
    media: Option<usize>,
    standalone_media: bool,
}

// Separate code before link stripping or emphasis parsing. Keep the literal
// snippet for copy, including pipes, underscores, and Markdown-looking text.
pub(super) fn inline(s: &str, ink: Style, copies: &mut Snippets) -> Line<'static> {
    let mut spans = vec![];
    let plain =
        |part: &str| crate::tui::chat::render::parse_inline_markdown(&markdown_text(part), ink);
    let mut rest = s;
    while let Some(i) = rest.find('`') {
        let tail = rest[i..].trim_start_matches('`');
        let marker = &rest[i..rest.len() - tail.len()];
        let Some((value, mut next)) = tail.split_once(marker) else {
            break;
        };
        let mut prefix = &rest[..i];
        if let Some(label) = prefix.strip_suffix('[') {
            if let Some((_, tail)) = next.strip_prefix("](").and_then(|s| s.split_once(')')) {
                prefix = label;
                next = tail;
            }
        }
        spans.extend(plain(prefix));
        let value = if value.starts_with(' ') && value.ends_with(' ') && !value.trim().is_empty() {
            &value[1..value.len() - 1]
        } else {
            value
        };
        if !value.trim().is_empty() {
            copies.push(Arc::from(value));
        }
        spans.push(Span::styled(
            value.to_owned(),
            style(ring()).bg(bar()).bold(),
        ));
        rest = next;
    }
    spans.extend(plain(rest));
    Line::from(spans)
}

fn prose(raw: &str, width: usize) -> Rendered {
    let mut out = Rendered::default();
    let t = raw.trim_start();
    if matches!(t.trim(), "---" | "***" | "___") {
        out.lines
            .push(Line::styled("─".repeat(width), style(edge())));
        return out;
    }
    let title = t.trim_start_matches('#');
    let (prefix, body, ink) = if title.len() < t.len() && title.starts_with(' ') {
        ("", title.trim(), style(ring()).bold())
    } else if t == ">" {
        ("│ ", "", style(dim()))
    } else if let Some(text) = t.strip_prefix("> ") {
        ("│ ", text, style(dim()).italic())
    } else if let Some(text) = t.strip_prefix("- ").or_else(|| t.strip_prefix("* ")) {
        ("• ", text, style(fg()))
    } else {
        ("", raw, style(fg()))
    };
    let line = inline(body, ink, &mut out.copies);
    out.lines = wrap(line, width.saturating_sub(prefix.width()).max(1), true);
    if !prefix.is_empty() {
        for (n, line) in out.lines.iter_mut().enumerate() {
            line.spans.insert(
                0,
                Span::styled(if n == 0 { prefix } else { "  " }, style(lav())),
            );
        }
    }
    out
}

// Soft-wrap only between graphemes; code retains indentation and all spaces.
fn wrap(line: Line<'static>, width: usize, words: bool) -> Vec<Line<'static>> {
    if line.width() <= width {
        return vec![line];
    }
    let mut lines = vec![];
    let mut current = Line::default();
    let mut used = 0;
    let mut word = Vec::new();
    let mut size = 0;
    let mut symbols = line.styled_graphemes(Style::default()).peekable();
    while let Some(g) = symbols.next() {
        size += g.symbol.width();
        let end = !words || g.symbol == " " || size >= width || symbols.peek().is_none();
        word.push(g);
        if end {
            if used > 0 && used + size > width {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            for g in word.drain(..) {
                let n = g.symbol.width();
                if used + n > width && used > 0 {
                    lines.push(std::mem::take(&mut current));
                    used = 0;
                }
                if let Some(last) = current.spans.last_mut().filter(|s| s.style == g.style) {
                    last.content.to_mut().push_str(g.symbol);
                } else {
                    current.push_span(Span::styled(g.symbol.to_owned(), g.style));
                }
                used += n;
            }
            size = 0;
        }
    }
    lines.push(current);
    lines
}

pub(super) fn register(copies: &mut Snippets, values: &Snippets) -> usize {
    let mut first = copies.len();
    for (i, value) in values.iter().enumerate() {
        let index = if copies.last().is_some_and(|v| Arc::ptr_eq(v, value)) {
            copies.len() - 1
        } else {
            copies.push(value.clone());
            copies.len() - 1
        };
        if i == 0 {
            first = index;
        }
    }
    first
}

pub(super) fn button(f: &mut Frame, r: Rect, targets: &mut Vec<(Rect, Target)>, index: usize) {
    let button = Rect::new(r.right() - 7, r.y, 7, 1);
    row(f, button, 0, " Copy ", style(ring()).bg(selection()).bold());
    targets.push((button, Target::Copy(index)));
}

impl Doc {
    pub(in crate::tui::chat::browser::reader) fn move_rendered(&mut self, delta: isize) {
        let last = self.lines.len().saturating_sub(1);
        if delta.unsigned_abs() == isize::MAX as usize {
            self.pos = if delta < 0 { 0 } else { last };
            self.part = if delta < 0 { 0 } else { usize::MAX };
            return;
        }
        for _ in 0..delta.unsigned_abs() {
            let height = self.heights.get(&self.pos).copied().unwrap_or(1);
            if delta > 0 {
                if self.part < height - 1 {
                    self.part += 1;
                } else if self.pos < last {
                    self.pos += 1;
                    self.part = 0;
                } else {
                    break;
                }
            } else if self.part > 0 {
                self.part -= 1;
            } else if self.pos > 0 {
                self.pos -= 1;
                self.part = self.heights.get(&self.pos).copied().unwrap_or(1) - 1;
            } else {
                break;
            }
        }
    }

    fn render_line(
        &mut self,
        i: usize,
        width: usize,
        file: &str,
        paths: &[(String, String)],
    ) -> Rendered {
        let index = self.index.get_or_init(|| Index::new(&self.lines));
        let raw = &self.lines[i];
        let out = index.row(i, raw, width).unwrap_or_else(|| {
            let mut out = prose(raw, width);
            if let Some(idx) = media::reference(file, raw, paths) {
                let path = &paths[idx].0;
                if let Some(kind) = media::Kind::of(path) {
                    let tag = format!("↵ {}  ", kind.label());
                    let name = filename(path, width.saturating_sub(tag.width()));
                    let caption = Line::from(vec![
                        Span::styled(tag, style(lav()).bold()),
                        Span::styled(name, style(ring())),
                    ]);
                    let trimmed = raw.trim();
                    if (trimmed.starts_with("<img ") || trimmed.starts_with("<source "))
                        && trimmed.ends_with('>')
                    {
                        out.lines.clear();
                    }
                    out.lines.push(caption);
                    out.media = Some(idx);
                    // A standalone Markdown label can be clicked as well as its caption.
                    // Keep surrounding prose and compound links selectable.
                    out.standalone_media = trimmed
                        .strip_prefix('!')
                        .unwrap_or(trimmed)
                        .starts_with('[')
                        && trimmed.ends_with(')')
                        && trimmed.matches("](").count() == 1;
                }
            }
            out
        });
        self.heights.insert(i, out.lines.len());
        out
    }
}

pub(super) fn file(f: &mut Frame, r: Rect, a: &mut Reader) {
    let Some(d) = a.docs.get_mut(&a.file).filter(|d| !d.lines.is_empty()) else {
        return;
    };
    let digits = d.lines.len().to_string().len().max(3);
    let (num, body) = split(r, (digits + 4) as u16);
    if d.wrap_width != body.width {
        d.heights.clear();
        d.wrap_width = body.width;
    }
    let width = body.width.saturating_sub(1) as usize;
    let height = r.height as usize;
    let current = d.render_line(d.pos, width, &a.file, &a.paths);
    d.part = d.part.min(current.lines.len() - 1);
    let mut above = vec![];
    let mut count = d.part;
    for i in (0..d.pos).rev() {
        if count >= height / 3 {
            break;
        }
        let line = d.render_line(i, width, &a.file, &a.paths);
        count += line.lines.len();
        above.push((i, line));
    }
    let mut skip = count.saturating_sub(height / 3);
    let mut y = 0;
    let pos = d.pos;
    let part = d.part;
    let mut selected = vec![];
    let mut others = vec![];
    let following =
        (pos + 1..d.lines.len()).map(|i| (i, d.render_line(i, width, &a.file, &a.paths)));
    for (i, line) in above
        .into_iter()
        .rev()
        .chain([(pos, current)])
        .chain(following)
    {
        if y >= height {
            break;
        }
        let start = skip.min(line.lines.len());
        skip -= start;
        if start == line.lines.len() {
            continue;
        }
        let idx = if a.prompt.is_none() && !a.help {
            let idx = register(&mut others, &line.copies);
            if i == pos {
                selected = line.copies.clone();
            }
            Some(idx)
        } else {
            None
        };
        let caption = line.lines.len() - 1;
        for (j, text) in line
            .lines
            .into_iter()
            .enumerate()
            .skip(start)
            .take(height - y)
        {
            let active = i == pos && j == part;
            let ground = if active { selection() } else { bg() };
            let number = if j == 0 {
                format!("{:>digits$}", i + 1)
            } else {
                " ".repeat(digits)
            };
            let mark = if active { "›" } else { " " };
            row(
                f,
                num,
                y,
                format!("{mark}{number} │"),
                style(if active { lav() } else { faint() }).bg(ground),
            );
            let area = sub(body, y as u16, 1);
            a.targets.push((sub(r, y as u16, 1), Target::Line(i)));
            if let Some(index) = line.media {
                if j == caption {
                    a.targets.push((area, Target::Media(index)));
                } else if line.standalone_media {
                    let hit = split(area, text.width().min(area.width as usize) as u16).0;
                    a.targets.push((hit, Target::Media(index)));
                }
            }
            if !line.button && !(line.media.is_some() && j == caption) {
                a.copy_map.markdown(r.x, area, &text);
            }
            let background = text.style.bg.unwrap_or(ground);
            row(f, area, 0, text, style(fg()).bg(background));
            if line.button && j == 0 {
                if let Some(idx) = idx {
                    button(f, area, &mut a.targets, idx);
                }
            }
            y += 1;
        }
    }
    if a.prompt.is_none() && !a.help {
        a.copies = others;
        a.focused = selected;
    }
}
