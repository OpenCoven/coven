use super::super::diff::MIN_SPLIT;
use super::*;

// One quiet row keeps controls outside native graphics placements. Allocate
// the exit first, then actions from the right. The filename gets the rest.
pub(super) fn focus_bar(f: &mut Frame, r: Rect, a: &mut Reader) {
    let Some(player) = &a.player else { return };
    band(f, r, card());
    let close = if r.width >= 44 {
        " Esc  Close "
    } else {
        " Esc "
    };
    let (exit, mut room) = split(r, close.width() as u16);
    row(f, exit, 0, close, style(ring()).bg(bar()).bold());
    a.targets.push((exit, Target::Key(K::Esc)));

    let mut action = |text: &str, key, primary| {
        let width = text.width() as u16;
        if room.width < width {
            return;
        }
        room.width -= width;
        let hit = Rect::new(room.right(), room.y, width, 1);
        let ink = if primary {
            style(ring()).bg(selection()).bold()
        } else {
            style(lav()).bg(bar())
        };
        row(f, hit, 0, text, ink);
        a.targets.push((hit, Target::Key(key)));
    };
    let view = player.graphics.view;
    if player.error.is_some() {
        action(" R Retry ", K::Char('R'), true);
        if r.width >= 40 {
            action(" o GitHub ", K::Char('o'), false);
        }
    } else if player.frame().is_some() {
        if player.animated() {
            let play = match (player.playing, r.width >= 56) {
                (true, true) => " Space  Pause ",
                (false, true) => " Space  Play  ",
                (true, false) => " Pause ",
                (false, false) => " Play  ",
            };
            action(play, K::Char(' '), true);
        }
        if !player.animated() || r.width >= 42 {
            if view.zoomed() {
                action(" + ", K::Char('+'), false);
                action(&format!(" {}× ", view.scale()), K::Char('0'), true);
                action(" − ", K::Char('-'), false);
            } else {
                action(" + Zoom ", K::Char('+'), false);
            }
        }
        if r.width >= 76 {
            action(" f Pane ", K::Char('f'), false);
        }
    }
    if player.animated() && room.width >= 37 {
        let time = format!(" {}  ", player.timeline());
        let w = time.width() as u16;
        if w + 12 <= room.width {
            room.width -= w;
            row(f, Rect::new(room.right(), r.y, w, 1), 0, time, style(dim()));
        }
    }
    let name = a.file.rsplit('/').next().unwrap_or_default();
    let label = filename(name, usize::from(room.width.saturating_sub(4)));
    let mut spans = vec![Span::styled(format!("  {label}"), style(fg()).bold())];
    let kind = player.kind.label();
    if usize::from(room.width) >= label.width() + kind.width() + 10 {
        spans.push(Span::styled(format!("  ·  {kind}"), style(dim())));
    }
    row(f, room, 0, Line::from(spans), style(fg()));
}

// Labels and mouse targets are emitted together. Paired keys have independent
// hit areas, including when they are the last control that fits.
pub(super) fn footer(f: &mut Frame, r: Rect, a: &mut Reader) {
    let t = a.tab;
    let y = r.bottom() - 1;
    let mut x = r.x;
    let has_preview = t == 0 && a.read && a.reference().is_some();
    let mut button = |keys: &[(K, &str)], label: &str| {
        let width = keys.iter().map(|(_, s)| s.width() + 1).sum::<usize>() + label.width() + 2;
        if width > usize::from(r.right() - x) {
            return;
        }
        let mut spans = vec![Span::raw(" ")];
        let mut start = x;
        let mut next = x + 1;
        for &(key, text) in keys {
            spans.push(Span::styled(format!("{text} "), style(lav()).bold()));
            next += text.width() as u16 + 1;
            if keys.len() > 1 {
                a.targets
                    .push((Rect::new(start, y, next - start, 1), Target::Key(key)));
                start = next;
            }
        }
        let area = Rect::new(x, y, width as u16, 1);
        if keys.len() == 1 {
            a.targets.push((area, Target::Key(keys[0].0)));
        }
        spans.push(Span::styled(format!("{label} "), style(dim())));
        row(f, area, 0, Line::from(spans), style(dim()));
        x = area.right();
    };
    button(&[(K::Char('?'), "?")], "Keys");
    if !a.read && !a.pane[t].filter.is_empty() {
        button(&[(K::Esc, "Esc")], "Clear");
    }
    if !a.copies.is_empty() {
        button(&[(K::Char('c'), "c")], "Copy");
    }
    if !a.errors[t].is_empty() {
        button(&[(K::Char('R'), "R")], "Retry");
        button(&[(K::Char('v'), "v")], "HTML");
        button(&[(K::Char('o'), "o")], "GitHub");
    } else if let Some(player) = a.player.as_ref().filter(|_| t == 0 && a.read) {
        if player.animated() {
            button(
                &[(K::Char(' '), "Space")],
                if player.playing { "Pause" } else { "Play" },
            );
        }
        let view = player.graphics.view;
        if player.frame().is_some() {
            button(&[(K::Char('f'), "f")], "Full");
            let zoom = if view.zoomed() {
                format!("{}×", view.scale())
            } else {
                "Zoom".into()
            };
            button(&[(K::Char('-'), "−"), (K::Char('+'), "+")], &zoom);
            if view.zoomed() {
                button(&[(K::Char('0'), "0")], "Fit");
            }
        }
        if player.error.is_some() {
            button(&[(K::Char('R'), "R")], "Retry");
        }
        button(
            &[(K::Esc, "Esc")],
            if player.back.is_some() {
                "Back"
            } else {
                "Tree"
            },
        );
        if player.animated() {
            button(&[(K::Char('h'), "h"), (K::Char('l'), "l")], "Frame");
            button(&[(K::Home, "Home")], "Start");
        }
        button(&[(K::Char('t'), "t")], "Files");
        button(&[(K::Char('b'), "b")], "Sidebar");
        button(&[(K::Char('o'), "o")], "GitHub");
    } else if t == 0 {
        if a.read {
            if has_preview {
                button(&[(K::Enter, "↵")], "Preview");
            }
            if let Some(doc) = a.docs.get(&a.file).filter(|d| !d.markdown) {
                if let Some(folds) = doc.folds.as_ref().filter(|v| v.children(doc.pos).is_some()) {
                    button(
                        &[(K::Char('z'), "z")],
                        if folds.closed(doc.pos) {
                            "Unfold"
                        } else {
                            "Fold"
                        },
                    );
                }
            }
        }
        button(&[(K::Char('t'), "t")], "Files");
        button(&[(K::Char('/'), "/")], "Find");
        button(&[(K::Char(':'), ":")], "Line");
        button(&[(K::Tab, "Tab")], "Pane");
        if a.docs.get(&a.file).is_some_and(|d| d.markdown) {
            button(&[(K::Char('m'), "m")], "Source");
        } else {
            button(&[(K::Char('r'), "r")], "README");
        }
    } else if t == 4 {
        if a.read {
            button(&[(K::Esc, "Esc")], "Files");
            if a.patch.hunks.len() > 1 {
                if r.width >= 65 {
                    button(&[(K::Char('p'), "p")], "Prev hunk");
                    button(&[(K::Char('n'), "n")], "Next hunk");
                } else {
                    button(&[(K::Char('p'), "p"), (K::Char('n'), "n")], "Hunk");
                }
            }
            if a.changed.len() > 1 {
                button(&[(K::Char('['), "["), (K::Char(']'), "]")], "File");
            }
            if a.patch.width >= MIN_SPLIT {
                button(
                    &[(K::Char('s'), "s")],
                    if a.patch.split { "Unified" } else { "Split" },
                );
            }
            if a.patch.split && a.patch.max_pan > 0 {
                button(&[(K::Char('h'), "h"), (K::Char('l'), "l")], "Pan");
            }
        } else {
            button(&[(K::Enter, "↵")], "Read");
            if a.pane[t].filter.is_empty() {
                button(&[(K::Esc, "Esc")], "Back");
            }
            button(&[(K::Char('/'), "/")], "Filter");
        }
        if !a.rows.is_empty() {
            button(&[(K::Char('f'), "f")], "Find");
            button(&[(K::Char('x'), "x")], "Viewed");
        }
    } else {
        if a.read {
            button(&[(K::Esc, "Esc")], "List");
        } else {
            button(&[(K::Enter, "↵")], "Read");
        }
        if t != 2 {
            button(&[(K::Char('d'), "d")], "Diff");
        }
        if !a.read {
            button(&[(K::Char('/'), "/")], "Filter");
        }
        button(&[(K::Char('g'), "g")], "Related");
        button(&[(K::Char('o'), "o")], "GitHub");
    }
    button(&[(K::Char('q'), "q")], "Repos");
}

type Keys = &'static [(&'static str, &'static str)];
const IMAGE: Keys = &[
    ("f", "Focus / pane"),
    ("+ −", "Zoom in / out"),
    ("Arrows", "Pan while zoomed"),
    ("0", "Fit to pane"),
    ("t", "Find file"),
    ("r", "Visit README"),
];
const MEDIA: Keys = &[
    ("f", "Focus / pane"),
    ("+ −", "Zoom in / out"),
    ("Arrows", "Pan while zoomed"),
    ("0", "Fit to pane"),
    ("Space", "Play / pause"),
    ("h l", "Step frames"),
    ("Home", "Restart"),
    ("t", "Find file"),
    ("r", "Visit README"),
];
const CODE: Keys = &[
    ("t", "Find file"),
    ("/", "Search file"),
    ("n N", "Next / previous"),
    (":", "Go to line"),
    ("@", "Symbol"),
    ("r", "Visit README"),
    ("m", "Markdown"),
    ("c", "Copy snippet"),
    ("P", "Bookmark"),
    ("z", "Fold / unfold"),
    ("h l", "Pan code"),
];
const ISSUES: Keys = &[
    ("c", "Copy snippet"),
    ("/", "Filter list"),
    ("g", "Related items"),
];
const REVIEW: Keys = &[
    ("c", "Copy snippet"),
    ("d", "View diff"),
    ("/", "Filter list"),
    ("g", "Related items"),
];
const DIFF: Keys = &[
    ("p n", "Prev / next hunk"),
    ("[ ]", "Prev / next file"),
    ("/", "Filter files"),
    ("s", "Split / unified"),
    ("f", "Find in patch · exact"),
    ("x", "Toggle viewed locally"),
    ("h l", "Pan split view"),
];
const MOVE: Keys = &[
    ("↑ ↓", "Move or scroll"),
    ("Enter", "Open selection"),
    ("b", "Toggle sidebar"),
    ("Tab", "Switch pane"),
    ("Esc", "Go back"),
    ("PgUp/Dn", "Page up / down"),
    ("Home/End", "First / last"),
];
const VIEWS: Keys = &[
    ("1–5", "Switch view"),
    ("q", "Repositories"),
    ("R", "Refresh"),
    ("o", "Open on GitHub"),
    ("v", "HTML explorer"),
    ("F2", "Return to chat"),
];

pub(super) fn help(f: &mut Frame, r: Rect, a: &mut Reader) {
    let current = match a.tab {
        0 if a.player.as_ref().is_some_and(|p| p.animated()) => MEDIA,
        0 if a.player.is_some() => IMAGE,
        0 => CODE,
        2 => ISSUES,
        4 if usize::from(r.width) < MIN_SPLIT => &DIFF[..3],
        4 => DIFF,
        _ => REVIEW,
    };
    let width = r.width.saturating_sub(2).min(76);
    let pad = if width >= 40 { 2 } else { 1 };
    let cols = if width >= 60 { 2 } else { 1 };
    let cell = (width - 2 - 2 * pad) / cols;
    let mut lines = vec![];
    for (title, entries) in [
        (TABS[a.tab], current),
        ("Navigation", MOVE),
        ("Views", VIEWS),
    ] {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(Line::styled(title, style(ring()).bold()));
        for chunk in entries.chunks(cols as usize) {
            let mut spans = vec![];
            for &(key, label) in chunk {
                spans.push(Span::styled(format!("{key:<9}"), style(lav()).bold()));
                spans.push(Span::styled(
                    format!("{label:<width$}", width = cell as usize - 9),
                    style(fg()),
                ));
            }
            lines.push(Line::from(spans));
        }
    }
    let height = (lines.len() as u16 + 5).min(r.height.saturating_sub(2));
    let area = Rect::new(
        r.x + (r.width - width) / 2,
        r.y + (r.height - height) / 2,
        width,
        height,
    );
    // Keep the underlying view recognizable without competing with the keys.
    f.buffer_mut()
        .set_style(r, style(edge()).bg(bg()).remove_modifier(Modifier::BOLD));
    f.render_widget(Clear, area);
    let frame = Block::bordered()
        .border_type(ratatui::widgets::BorderType::Rounded)
        .title(Line::styled(" Keyboard shortcuts ", style(fg()).bold()))
        .border_style(style(lav()))
        .style(style(fg()).bg(card()));
    f.render_widget(frame, area);
    let inner = area.inner(Margin::new(1 + pad, 1));
    let space = if inner.height >= 8 { 1 } else { 0 };
    let count = (inner.height - 1 - 2 * space) as usize;
    a.help_page = count.max(1);
    a.help_scroll = a.help_scroll.min(lines.len().saturating_sub(count));
    for (y, line) in lines.iter().skip(a.help_scroll).take(count).enumerate() {
        row(f, inner, y + space as usize, line.clone(), style(dim()));
    }
    let bottom = inner.bottom() - 1;
    let footer = Rect::new(inner.x, bottom, inner.width, 1);
    let text = if lines.len() > count {
        "Esc Close|↑↓ Scroll"
    } else {
        "Esc Close"
    };
    row(f, footer, 0, hints(text), style(dim()));
    a.targets
        .push((Rect::new(inner.x, bottom, 11, 1), Target::Key(K::Esc)));
    if lines.len() > count {
        let progress = format!("{}/{}", a.help_scroll + count, lines.len());
        if progress.width() + 22 <= inner.width as usize {
            row(
                f,
                Rect::new(
                    inner.right() - progress.len() as u16,
                    bottom,
                    progress.len() as u16,
                    1,
                ),
                0,
                progress,
                style(faint()),
            );
        }
    }
}
