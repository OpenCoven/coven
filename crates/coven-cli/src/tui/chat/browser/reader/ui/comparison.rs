use super::super::diff::Side;
use super::*;

pub(super) fn short(body_height: u16) -> bool {
    body_height <= 12
}

pub(super) fn status(a: &Reader, width: usize, short: bool) -> String {
    let p = &a.pane[4];
    let files = a.indices(4).len();
    if files == 0 {
        return "No changed files".into();
    }
    let h = &a.patch.hunks;
    let file = format!("File {}/{}", p.pos + 1, files);
    if !a.read && a.narrow {
        return format!("{file}  ·  Enter Open");
    }
    let mut text = if short {
        let layout = if a.patch.split { "Split" } else { "Unified" };
        if files == 1 {
            layout.to_string()
        } else {
            format!("{layout} {}/{}", p.pos + 1, files)
        }
    } else {
        file
    };
    if !h.is_empty() {
        text += &format!(
            "  ·  Hunk {}/{}",
            h.partition_point(|&v| v <= p.scroll).max(1),
            h.len()
        );
    }
    if short {
        if let Some(i) = a.selected(4) {
            let file = &a.changed[i];
            let counts = format!("  +{} −{}", file.add, file.del);
            if text.width() + counts.width() < width {
                text += &counts;
            }
        }
    }
    if width >= 54 && !a.patch.lines.is_empty() {
        text += &format!("  ·  Row {}/{}", p.scroll + 1, a.patch.lines.len());
    }
    if width >= 72 && a.patch.split && p.x > 0 {
        text += &format!("  ·  Col {}", p.x + 1);
    }
    let progress = format!("  ·  {}/{} viewed", a.viewed.len(), a.changed.len());
    if !a.viewed.is_empty() && text.width() + progress.width() < width {
        text += &progress;
    }
    text
}

fn colors(side: Side) -> (Color, Color, &'static str) {
    match side {
        Side::Both => (fg(), bg(), " "),
        Side::Plus => (ring(), theme::reader::addition(), "+"),
        Side::Minus => (dim(), card(), "−"),
    }
}

pub(super) fn draw(f: &mut Frame, r: Rect, a: &mut Reader) {
    let Some(i) = a.selected(4) else {
        row(f, r, 1, " No changed files", style(dim()));
        return;
    };
    let file = &a.changed[i];
    let p = &mut a.pane[4];
    let layout = &mut a.patch;
    layout.reflow(&a.rows, r.width as usize, a.split_override, &mut p.scroll);
    a.max_scroll = layout.lines.len().saturating_sub(1);
    p.scroll = p.scroll.min(a.max_scroll);
    p.x = p.x.min(layout.max_pan);
    let (left, right) = split(r, r.width / 2);
    let stats_height = usize::from(!short(r.height));
    if stats_height > 0 {
        let label = if layout.split {
            row(f, left, 0, " − Before", style(dim()).bg(card()));
            "│ + After   "
        } else {
            " Unified   "
        };
        let stats = Line::from(vec![
            Span::styled(label, style(dim())),
            Span::styled(format!("+{}", file.add), style(ring()).bold()),
            Span::styled(format!("  −{}", file.del), style(dim()).bold()),
        ]);
        row(
            f,
            if layout.split { right } else { r },
            0,
            stats,
            style(fg()).bg(card()),
        );
    }
    let digits = layout.digits;
    let height = r.height as usize - stats_height;
    // The cursor can reach the last hunk without leaving a blank screen below it.
    let top = p.scroll.min(layout.lines.len().saturating_sub(height));
    for (y, line) in layout.lines.iter().enumerate().skip(top).take(height) {
        let source = &a.rows[line.index];
        let offset = y - top + stats_height;
        let current = y == p.scroll;
        if !source.label.is_empty() {
            let heading = if source.label.starts_with("@@") {
                let n = layout.hunks.partition_point(|&h| h <= y);
                let caption = source
                    .label
                    .split_once("@@ ")
                    .map(|(_, v)| v)
                    .unwrap_or_default();
                let (range, title) = caption.split_once(" @@").unwrap_or((caption, ""));
                let cursor = if current { "›" } else { " " };
                let prefix = format!("{cursor} Hunk {n}  ");
                let title = title.trim();
                let space = (r.width as usize).saturating_sub(prefix.width() + 1);
                let rest = if title.is_empty() {
                    headline(range, space)
                } else if space >= range.width() + 23 {
                    // Preserve the coordinates even when GitHub clips a signature.
                    let caption = headline(title, space - range.width() - 3);
                    format!("{caption}   {range}")
                } else {
                    headline(title, space)
                };
                Line::from(vec![
                    Span::styled(prefix, style(lav()).bold()),
                    Span::raw(rest),
                ])
            } else {
                Line::raw(format!(" {}", source.label))
            };
            row(
                f,
                r,
                offset,
                heading,
                style(if current { fg() } else { dim() }).bg(if current {
                    selection()
                } else {
                    bar()
                }),
            );
            continue;
        }
        if layout.split {
            for (side, area, cell) in [
                (Side::Minus, left, &source.left),
                (Side::Plus, right, &source.right),
            ] {
                let boundary = if side == Side::Plus {
                    "│"
                } else if current {
                    "›"
                } else {
                    " "
                };
                let Some((n, text)) = cell else {
                    row(f, area, offset, boundary, style(edge()).bg(card()));
                    continue;
                };
                let (ink, ground, sign) = colors(if source.change { side } else { Side::Both });
                let prefix = format!("{boundary}{n:>digits$} {sign} ");
                let space = (area.width as usize).saturating_sub(prefix.width());
                let (crop, pad, more) = window(text, p.x, space);
                let text_area = split(sub(area, offset as u16, 1), (prefix.width() + pad) as u16).1;
                a.copy_map.add(area.x, text_area, &text[crop.clone()]);
                let mut parts = vec![Span::styled(
                    prefix,
                    style(if current {
                        ring()
                    } else if source.change {
                        ink
                    } else {
                        faint()
                    }),
                )];
                if pad > 0 {
                    parts.push(Span::raw(" ".repeat(pad)));
                }
                parts.extend(source.paint(side == Side::Plus, crop, &a.syntax, line.index));
                if more {
                    parts.push(Span::styled("›", style(faint())));
                }
                row(f, area, offset, Line::from(parts), style(ink).bg(ground));
            }
        } else {
            let cell = if line.side == Side::Plus {
                &source.right
            } else {
                &source.left
            };
            let Some((_, text)) = cell else {
                continue;
            };
            let (ink, ground, sign) = colors(line.side);
            let number = |cell: &Option<(usize, String)>, visible: bool| {
                if line.start == 0 && visible {
                    cell.as_ref().map(|v| v.0.to_string()).unwrap_or_default()
                } else {
                    String::new()
                }
            };
            let old = number(&source.left, line.side != Side::Plus);
            let new = number(&source.right, line.side != Side::Minus);
            let marker = if line.start == 0 { sign } else { "↳" };
            let cursor = if current { "›" } else { " " };
            // On narrow screens keep just the relevant source coordinate.
            // Removals refer to the original and context follows the new file.
            let prefix = if layout.compact() {
                let location = if line.side == Side::Minus { old } else { new };
                format!("{cursor}{location:>digits$} ")
            } else {
                format!("{cursor}{old:>digits$} {new:>digits$} ")
            };
            let value = &text[line.start..line.end];
            let text_area = split(sub(r, offset as u16, 1), prefix.width() as u16 + 2).1;
            a.copy_map.add(r.x, text_area, value);
            let mut parts = vec![
                Span::styled(prefix, style(if current { ring() } else { faint() })),
                Span::styled(format!("{marker} "), style(ink).bold()),
            ];
            parts.extend(source.paint(
                line.side != Side::Minus,
                line.start..line.end,
                &a.syntax,
                line.index,
            ));
            row(f, r, offset, Line::from(parts), style(ink).bg(ground));
        }
    }
}

// If a pan bisects a wide glyph, reserve its remaining cell without
// putting a synthetic space or the overflow chevron in the clipboard.
fn window(text: &str, x: usize, width: usize) -> (std::ops::Range<usize>, usize, bool) {
    use unicode_segmentation::UnicodeSegmentation;
    let mut col = 0;
    let mut start = None;
    let mut pad = 0;
    let mut last_fit = 0;
    for (i, g) in text.grapheme_indices(true) {
        if col >= x && start.is_none() {
            start = Some(i);
            pad = (col - x).min(width.saturating_sub(1));
            last_fit = i;
        }
        col += g.width();
        if let Some(begin) = start {
            if col > x + width {
                return (begin..last_fit, pad, width > 0);
            }
            if col < x + width {
                last_fit = i + g.len();
            }
        }
    }
    (start.unwrap_or(text.len())..text.len(), pad, false)
}

#[cfg(test)]
mod tests {
    use super::window;

    #[test]
    fn panning_does_not_split_double_width_glyphs_or_copy_the_chevron() {
        let text = "雨e\u{301}👩‍💻abcd";
        let (crop, pad, more) = window(text, 1, 6);
        assert_eq!((&text[crop], pad, more), ("e\u{301}👩‍💻a", 1, true));
        let (crop, pad, more) = window(text, 3, 6);
        assert_eq!((&text[crop], pad, more), ("👩‍💻abcd", 0, false));
    }
}
