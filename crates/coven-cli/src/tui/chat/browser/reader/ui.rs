use super::{graphics, media, Item, Reader, Target, K};
use crate::theme::{
    self,
    reader::{dim, edge, faint, fg, lav, ring},
    Appearance, Rgb, Surface,
};
use image::GenericImageView;
use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Clear, Paragraph},
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};
pub const TABS: [&str; 5] = ["Code", "PRs", "Issues", "Commits", "Diff"];
fn bg() -> Color {
    Surface::Ground.color()
}
fn card() -> Color {
    Surface::Card.color()
}
fn bar() -> Color {
    Surface::Field.color()
}
fn selection() -> Color {
    Surface::Selection.color()
}
fn style(c: Color) -> Style {
    Style::default().fg(c)
}
fn band(f: &mut Frame, r: Rect, background: Color) {
    f.render_widget(Block::default().style(style(fg()).bg(background)), r)
}
fn row<'a>(f: &mut Frame, r: Rect, n: usize, line: impl Into<Line<'a>>, s: Style) {
    if n < r.height as usize && r.width > 0 {
        f.render_widget(
            Paragraph::new(line.into()).style(s),
            Rect::new(r.x, r.y + n as u16, r.width, 1),
        )
    }
}
fn sub(r: Rect, y: u16, h: u16) -> Rect {
    Rect::new(
        r.x,
        r.y + y.min(r.height),
        r.width,
        h.min(r.height.saturating_sub(y)),
    )
}
fn split(r: Rect, w: u16) -> (Rect, Rect) {
    let w = w.min(r.width);
    (
        Rect::new(r.x, r.y, w, r.height),
        Rect::new(r.x + w, r.y, r.width - w, r.height),
    )
}
fn cut(s: &str, x: usize, w: usize) -> String {
    let mut n = 0;
    let mut out = String::new();
    for c in s.chars() {
        let width = c.width().unwrap_or(0);
        if n + width > x + w {
            break;
        }
        if n >= x {
            out.push(c)
        }
        n += width
    }
    out
}
fn headline(s: &str, w: usize) -> String {
    if s.width() > w && w > 0 {
        format!("{}…", cut(s, 0, w - 1).trim_end())
    } else {
        cut(s, 0, w)
    }
}
// Keep both the distinguishing prefix and the extension in a narrow tree.
fn filename(s: &str, w: usize) -> String {
    if s.width() <= w || w < 5 {
        return headline(s, w);
    }
    let end = (w / 2).min(9);
    format!("{}{}", cut(s, 0, w - end - 1), tail(s, end + 1))
}
fn tail(s: &str, w: usize) -> String {
    let n = s.width();
    if n > w && w > 1 {
        format!("…{}", cut(s, n - w + 1, w - 1))
    } else {
        s.to_string()
    }
}
pub(super) fn item_id(i: &Item) -> String {
    if i.id.len() == 40 {
        i.id[..7].into()
    } else {
        format!("#{}", i.id)
    }
}
fn hints(s: &str) -> Line<'static> {
    let mut spans = vec![];
    for pair in s.split('|') {
        let (k, v) = pair.split_once(' ').unwrap_or((pair, ""));
        spans.push(Span::styled(format!(" {k} "), style(lav()).bold()));
        spans.push(Span::styled(format!("{v} "), style(dim())))
    }
    Line::from(spans)
}
// Keep source coordinates intact in reading mode. Render common README
// badges, links and table rows as text without fetching any embedded assets.
fn markdown_text(line: &str) -> std::borrow::Cow<'_, str> {
    use regex::Regex;
    use std::{borrow::Cow, sync::LazyLock};
    static LINKS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\[!\[([^\]]*)\]\([^)]+\)\]\([^)]+\)|!?\[([^\]]+)\]\([^)]+\)").unwrap()
    });
    static LOGO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?i)^<img\s+[^>]*?\balt="([^"]*)"[^>]*>$"#).unwrap());
    let t = line.trim();
    if matches!(
        t,
        "<p align=\"center\">" | "</p>" | "<details>" | "</details>"
    ) {
        return Cow::Borrowed("");
    }
    if let Some(s) = t
        .strip_prefix("<summary>")
        .and_then(|s| s.strip_suffix("</summary>"))
    {
        return Cow::Owned(format!("# {s}"));
    }
    if let Some(c) = LOGO.captures(t) {
        return Cow::Owned(c[1].to_owned());
    }
    LINKS.replace_all(line, "$1$2")
}

fn shade(s: &str) -> Line<'static> {
    let t = s.trim_start();
    if t.starts_with("//") || t.starts_with("# ") {
        return Line::styled(s.to_owned(), style(faint()).italic());
    }
    let mut parts = vec![];
    let mut quoted = false;
    for piece in s.split_inclusive('"') {
        let segment = piece.strip_suffix('"').unwrap_or(piece);
        if quoted {
            parts.push(Span::styled(segment.to_string(), style(ring())))
        } else {
            let mut start = 0;
            let mut func = false;
            for (i, c) in segment
                .char_indices()
                .chain(std::iter::once((segment.len(), ' ')))
            {
                if c.is_alphanumeric() || c == '_' {
                    continue;
                }
                let w = &segment[start..i];
                if !w.is_empty() {
                    let color = match w {
                        "use" | "pub" | "fn" | "enum" | "impl" | "match" | "struct" | "self"
                        | "let" | "const" | "mod" | "if" | "else" | "mut" | "return" | "for"
                        | "in" | "type" | "async" | "await" | "true" | "false" | "def"
                        | "class" | "function" | "import" | "from" | "trait" => lav(),
                        _ if func || c == '(' => fg(),
                        _ if w.starts_with(char::is_uppercase) => ring(),
                        _ if w.starts_with(char::is_numeric) => ring(),
                        _ => fg(),
                    };
                    parts.push(Span::styled(w.to_string(), style(color)));
                    func = w == "fn"
                }
                if i < segment.len() {
                    parts.push(Span::styled(c.to_string(), style(dim())))
                }
                start = i + c.len_utf8()
            }
        }
        if piece.ends_with('"') {
            quoted = !quoted;
            parts.push(Span::styled("\"", style(ring())))
        }
    }
    Line::from(parts)
}
fn sidebar(f: &mut Frame, r: Rect, a: &mut Reader) {
    let t = a.tab;
    let ids = a.indices(t);
    let pos = a.pane[t].pos;
    band(f, r, card());
    let repo = a.project.repository().unwrap_or_default();
    let name = super::super::render::short(repo, r.width.saturating_sub(6) as usize);
    row(
        f,
        r,
        0,
        format!(" {name}"),
        style(if a.read { dim() } else { ring() }).bg(bar()).bold(),
    );
    a.copy_map
        .value(r.x, Rect::new(r.x + 1, r.y, r.width - 5, 1), &name, repo);
    let button = Rect::new(r.right() - 4, r.y, 4, 1);
    row(f, button, 0, " b ‹", style(lav()).bg(bar()).bold());
    a.targets.push((button, Target::Key(K::Char('b'))));
    let stride = if t == 0 {
        1
    } else if t == 4 {
        2
    } else {
        3
    };
    let h = r.height.saturating_sub(1) as usize / stride;
    let start = pos.saturating_sub(h / 2).min(ids.len().saturating_sub(h));
    for (j, &idx) in ids.iter().skip(start).take(h).enumerate() {
        let sel = j + start == pos;
        let s = if sel {
            style(fg()).bold().bg(selection())
        } else {
            style(dim()).bg(card())
        };
        let mark = if sel { "›" } else { " " };
        let y = 1 + j * stride;
        a.targets
            .push((sub(r, y as u16, stride as u16), Target::Entry(j + start)));
        if t == 0 {
            let e = &a.tree[idx];
            let icon = if e.dir {
                if a.dirs.contains(&e.name) {
                    "▾"
                } else {
                    "▸"
                }
            } else if let Some(kind) = media::Kind::of(&e.name) {
                if matches!(kind, media::Kind::Video(_) | media::Kind::Gif) {
                    "▶"
                } else {
                    "▧"
                }
            } else if e.name == a.file {
                "◆"
            } else {
                "·"
            };
            let indent = (e.depth * 2).min((r.width as usize / 3).min(20));
            let name = e.name.rsplit('/').next().unwrap();
            let label = filename(name, r.width as usize - indent - 5);
            let x = r.x + 4 + indent as u16;
            a.copy_map.value(
                r.x,
                Rect::new(x, r.y + y as u16, r.right() - x, 1),
                &label,
                &e.name,
            );
            row(f, r, y, format!("{mark}{:indent$} {icon} {label}", ""), s)
        } else if t == 4 {
            let v = &a.changed[idx];
            let check = if a.viewed.contains(&idx) {
                "[x]"
            } else {
                "[ ]"
            };
            a.targets.push((
                Rect::new(r.x + 2, r.y + y as u16, 3, 1),
                Target::Viewed(idx),
            ));
            row(
                f,
                r,
                y,
                format!(
                    "{mark} {check} {}",
                    tail(&v.name, r.width.saturating_sub(7) as usize)
                ),
                s,
            );
            row(
                f,
                r,
                y + 1,
                Line::from(vec![
                    Span::raw(format!("  {} ", v.status)),
                    Span::styled(format!("+{}", v.add), style(ring())),
                    Span::styled(format!(" −{}", v.del), style(dim())),
                ]),
                s,
            )
        } else {
            let v = &a.lists[t][idx];
            let id = format!("{mark} {}  ", item_id(v));
            let state = if t == 3 { "" } else { &v.state };
            let by = v.meta.split(['·', '\n']).next().unwrap_or_default().trim();
            let room = (r.width as usize).saturating_sub(id.width() + state.width() + 1);
            let author = headline(by, room);
            let gap = room.saturating_sub(author.width());
            row(
                f,
                r,
                y,
                Line::from(vec![
                    Span::raw(id),
                    Span::styled(state, style(state_color(state))),
                    Span::styled(
                        format!("{:gap$}{author}", ""),
                        style(faint()).remove_modifier(Modifier::BOLD),
                    ),
                ]),
                s,
            );
            let width = r.width.saturating_sub(3).max(1) as usize;
            let lines = textwrap::wrap(&v.title, width);
            for k in 0..2 {
                let line = lines.get(k).map(|v| v.as_ref()).unwrap_or_default();
                let label = if k == 1 && lines.len() > 2 {
                    format!("{}…", cut(line, 0, width - 1).trim_end())
                } else {
                    headline(line, width)
                };
                a.copy_map.value(
                    r.x,
                    Rect::new(r.x + 2, r.y + (y + k + 1) as u16, r.width - 2, 1),
                    &label,
                    &v.title,
                );
                row(f, r, y + k + 1, format!("  {label}"), s)
            }
        }
    }
    if ids.is_empty() && !a.busy[t] {
        row(f, r, 2, " No items", style(faint()))
    }
}
fn preview(f: &mut Frame, r: Rect, a: &mut Reader) {
    let Some(player) = a.player.as_mut() else {
        return;
    };
    if r.is_empty() {
        return;
    }
    let Some(src) = player.frame() else {
        let msg = player.error.clone().unwrap_or_else(|| player.status());
        let text = Paragraph::new(msg)
            .centered()
            .style(style(dim()))
            .wrap(ratatui::widgets::Wrap { trim: true });
        f.render_widget(
            text,
            sub(r, r.height.saturating_sub(2) / 2, r.height.min(3)),
        );
        return;
    };
    if player.graphics.protocol != graphics::Protocol::Cells {
        if !a.help && a.prompt.is_none() {
            a.packet = player
                .graphics
                .draw(f.buffer_mut(), r, &src, player.index, player.playing);
            if a.packet.is_none() && !player.playing {
                row(
                    f,
                    r,
                    usize::from(r.height / 2),
                    Line::raw("Rendering…").centered(),
                    style(dim()),
                );
            }
        }
        return;
    }
    let part = player.graphics.view.portion(&src);
    let src = &*part;
    // Two vertically stacked pixels per cell preserve the aspect ratio.
    let scale =
        (r.width as f32 / src.width() as f32).min(2.0 * r.height as f32 / src.height() as f32);
    let w = ((scale * src.width() as f32).round() as u32).clamp(1, u32::from(r.width));
    let h = ((scale * src.height() as f32).round() as u32).clamp(1, u32::from(r.height) * 2);
    let x0 = r.x + (r.width - w as u16) / 2;
    let y0 = r.y + (r.height - h.div_ceil(2) as u16) / 2;
    let mode = theme::mode();
    let base = Surface::Ground.rgb(theme::appearance());
    let pixels = image::imageops::resize(src, w, h, image::imageops::FilterType::Triangle);
    let pixel = |x, y| {
        if y >= h {
            return base;
        }
        base.composite(pixels.get_pixel(x, y).0)
    };
    let color = |c| theme::ratatui_color_for(c, mode, Appearance::Dark);
    let buf = f.buffer_mut();
    for y in (0..h).step_by(2) {
        for x in 0..w {
            let top = pixel(x, y);
            let bottom = pixel(x, y + 1);
            let cell = &mut buf[(x0 + x as u16, y0 + (y / 2) as u16)];
            if mode == theme::TerminalMode::NoColor {
                let luma = |c: Rgb| 3 * c.r as usize + 6 * c.g as usize + c.b as usize;
                cell.set_char(b" .:-=+*#%@"[(luma(top) + luma(bottom)) / 512] as char);
            } else {
                cell.set_char('▀').set_fg(color(top)).set_bg(color(bottom));
            }
        }
    }
}
fn code(f: &mut Frame, r: Rect, a: &mut Reader) {
    if a.player.is_some() {
        preview(f, r, a);
        return;
    }
    let Some(d) = a.docs.get_mut(&a.file) else {
        return;
    };
    let width = d.lines.len().to_string().len().max(3);
    let h = r.height as usize;
    if d.markdown {
        markdown::file(f, r, a);
        return;
    }
    let folds = d
        .folds
        .get_or_insert_with(|| super::folds::Folds::new(&d.lines));
    let start = folds
        .index(d.pos)
        .saturating_sub(h / 2)
        .min(folds.count().saturating_sub(h));
    let (num, body) = split(r, (width + 4) as u16);
    for (y, index) in (start..folds.count()).take(h).enumerate() {
        let i = folds.source(index);
        let sel = i == d.pos;
        let background = if sel { selection() } else { bg() };
        a.targets.push((sub(r, y as u16, 1), Target::Line(i)));
        let mut mark = " ";
        let mut suffix = String::new();
        if let Some(children) = folds.children(i) {
            if folds.closed(i) {
                mark = "▸";
                suffix = format!("  … {children}");
            } else {
                mark = "▾";
            }
            a.targets.push((
                Rect::new(num.right() - 3, num.y + y as u16, 3, 1),
                Target::Fold(i),
            ));
        }
        row(
            f,
            num,
            y,
            Line::from(vec![
                Span::styled(
                    format!("{}{:>width$}", if sel { "›" } else { " " }, i + 1),
                    style(if sel { fg() } else { faint() }),
                ),
                Span::styled(format!(" {mark} "), style(lav()).bold()),
            ]),
            style(dim()).bg(background),
        );
        let space = (body.width as usize).saturating_sub(suffix.width());
        let visible = cut(&d.lines[i], d.x, space);
        a.copy_map.add(r.x, sub(body, y as u16, 1), &visible);
        let mut content = shade(&visible);
        if !suffix.is_empty() {
            content.push_span(Span::styled(suffix, style(lav()).bold()));
        }
        row(f, body, y, content, style(fg()).bg(background));
    }
}
mod markdown;
pub(super) use markdown::Index;
mod story;
pub(super) use story::Story;
mod comparison;
mod controls;

fn state_color(state: &str) -> Color {
    match state {
        "OPEN" | "MERGED" => lav(),
        _ => dim(),
    }
}

pub fn draw(f: &mut Frame, a: &mut Reader) {
    let r = f.area();
    band(f, r, bg());
    let t = a.tab;
    let focus = t == 0 && a.read && a.player.as_ref().is_some_and(|p| p.graphics.view.full);
    if r.height < 2 || (r.width < 32 || r.height < 9) && (!focus || a.prompt.is_some() || a.help) {
        row(f, r, 0, "F2 Chat · Need 32×9", style(dim()));
        return;
    }
    if focus {
        // Leave a single control row below the image (also prevents a
        // graphics terminal scrolling when it advances its cursor).
        let body = sub(r, 0, r.height - 1);
        a.targets.push((body, Target::Body));
        preview(f, body, a);
        controls::focus_bar(f, sub(r, r.height - 1, 1), a);
        if a.prompt.is_some() || a.help {
            overlay(f, r, a);
        }
        return;
    }
    let w = r.width as usize;
    // On a single-file comparison the file name is already in the header.
    // Esc or Tab can still open the list explicitly.
    a.narrow = if t == 4 {
        r.width < 128 || a.changed.len() == 1
    } else {
        r.width < 88
    };
    let show = a.sidebar_visible();
    let room = w - 9;
    let chat = Rect::new(r.right() - 9, r.y, 9, 1);
    row(f, chat, 0, " F2 Chat", style(lav()).bg(card()));
    a.targets.push((chat, Target::Key(K::F(2))));
    let mut x = r.x;
    let mut tabs = vec![];
    for (i, s) in TABS.iter().enumerate() {
        // Retain all five labels as long as they fit, then prioritize
        // the active view and PRs. The number keys are always available.
        let label = if room >= 39 {
            s
        } else if room >= 35 {
            ["Code", "PRs", "Issues", "Log", "Diff"][i]
        } else if room >= 29 {
            ["Code", "PRs", "Iss", "Log", "Δ"][i]
        } else if i == t || i == 1 {
            s
        } else {
            ""
        };
        let background = if i == t { selection() } else { bg() };
        let pad = if room >= 44 { " " } else { "" };
        let trail = if label.is_empty() { "" } else { " " };
        let width = (pad.len() + 2 + label.width() + trail.len()) as u16;
        a.targets.push((
            Rect::new(x, r.y, width, 1),
            Target::Key(K::Char((b'1' + i as u8) as char)),
        ));
        x += width;
        tabs.push(Span::styled(
            format!("{pad}{} ", i + 1),
            style(lav()).bg(background),
        ));
        tabs.push(Span::styled(
            format!("{label}{trail}"),
            if i == t {
                style(fg()).bold().bg(background)
            } else {
                style(dim())
            },
        ))
    }
    row(
        f,
        Rect::new(r.x, r.y, room as u16, 1),
        0,
        Line::from(tabs),
        style(dim()),
    );
    let content = sub(r, 1, r.height - 3);
    let sw = if !show {
        0
    } else if a.narrow {
        r.width
    } else if t == 4 || t == 0 {
        (r.width / 4).clamp(23, 40)
    } else {
        (r.width / 3).clamp(29, 50)
    };
    let (left, right) = split(content, sw);
    a.height = if a.read {
        // Page by visible rows. The diff normally reserves an extra line
        // for stats, but combines it with the status on short screens.
        let reserved = if t == 4 && !comparison::short(content.height - 1) {
            2
        } else {
            1
        };
        content.height.saturating_sub(reserved) as usize
    } else {
        (content.height.saturating_sub(1) as usize
            / match t {
                0 => 1,
                4 => 2,
                _ => 3,
            })
        .max(1)
    };
    if sw > 0 {
        sidebar(f, left, a)
    }
    if right.width > 0 {
        let mut heading = sub(right, 0, 1);
        if !show {
            let button = Rect::new(right.x, right.y, 4, 1);
            row(f, button, 0, " b ›", style(lav()).bg(bar()).bold());
            a.targets.push((button, Target::Key(K::Char('b'))));
            heading = split(heading, 4).1;
            let repo = a.project.repository().unwrap_or_default();
            if heading.width as usize >= repo.width() + 53 {
                let (name, rest) = split(heading, repo.width() as u16 + 4);
                row(f, name, 0, format!(" {repo}  │"), style(dim()).bg(bar()));
                heading = rest;
            }
        }
        let width = heading.width as usize;
        let header = match t {
            0 => Line::raw(format!(" {}", tail(&a.file, width.saturating_sub(2)))),
            4 => {
                let id = a
                    .source
                    .as_ref()
                    .map_or_else(|| "Diff".into(), |(_, v)| item_id(v));
                let path = a
                    .selected(4)
                    .map_or("Choose a comparison", |i| a.changed[i].name.as_str());
                let check = if let Some(i) = a.selected(4).filter(|_| !show && width >= 26) {
                    a.targets.push((
                        Rect::new(heading.x + 1, heading.y, 3, 1),
                        Target::Key(K::Char('x')),
                    ));
                    if a.viewed.contains(&i) {
                        "[x] "
                    } else {
                        "[ ] "
                    }
                } else {
                    ""
                };
                let prefix = format!(" {check}{id}  /  ");
                Line::raw(format!(
                    "{prefix}{}",
                    tail(path, width.saturating_sub(prefix.width() + 1))
                ))
            }
            _ => a
                .detail()
                .map(|v| {
                    let kind = ["", "PR", "Issue", "Commit"][t];
                    let label = if a.pane[t].scroll == 0 {
                        format!(" {kind} {}  ", item_id(v))
                    } else {
                        format!(" {}  ", item_id(v))
                    };
                    let state = if t == 3 {
                        String::new()
                    } else {
                        format!("{}  ", v.state)
                    };
                    let room = width.saturating_sub(label.width() + state.width() + 1);
                    Line::from(vec![
                        Span::raw(label),
                        Span::styled(state, style(state_color(&v.state))),
                        Span::styled(
                            if a.pane[t].scroll == 0 {
                                String::new()
                            } else {
                                headline(&v.title, room)
                            },
                            style(fg()),
                        ),
                    ])
                })
                .unwrap_or_default(),
        };
        row(
            f,
            heading,
            0,
            header,
            style(if a.read { ring() } else { dim() }).bg(bar()).bold(),
        );
        let body = sub(right, 1, right.height - 1);
        a.targets.push((body, Target::Body));
        let showing = if t == 0 {
            a.docs.contains_key(&a.file) || a.player.is_some()
        } else {
            a.loaded[t]
        };
        if !showing && a.busy[t] {
            row(f, body, 1, " Connecting to GitHub…", style(dim()))
        } else if !showing && !a.errors[t].is_empty() {
            for (i, l) in textwrap::wrap(&a.errors[t], body.width.saturating_sub(3).max(1) as usize)
                .iter()
                .enumerate()
            {
                row(f, body, i + 1, format!(" {l}"), style(dim()))
            }
        } else {
            match t {
                0 => code(f, body, a),
                4 => comparison::draw(f, body, a),
                _ => story::draw(f, body, a),
            }
        }
    }
    let mut info = if !a.notice.is_empty() {
        a.notice.clone()
    } else if a.busy[t] {
        "Loading GitHub…".into()
    } else if !a.errors[t].is_empty() {
        a.errors[t].clone()
    } else if let Some(player) = a.player.as_ref().filter(|_| t == 0) {
        if player.error.is_some() {
            format!("{}  ·  Preview unavailable", player.kind.label())
        } else {
            player.status()
        }
    } else if t == 0 {
        a.docs
            .get(&a.file)
            .map(|d| {
                let mode = if d.markdown { "Markdown" } else { "Source" };
                if d.markdown {
                    return format!("Ln {} / {}  ·  Markdown", d.pos + 1, d.lines.len());
                }
                if w < 58 {
                    return format!("Ln {} / {}  ·  {mode}", d.pos + 1, d.lines.len());
                }
                format!(
                    "Ln {} / {}  ·  Col {}  ·  {}  ·  {} files",
                    d.pos + 1,
                    d.lines.len(),
                    d.x + 1,
                    mode,
                    a.paths.len()
                )
            })
            .unwrap_or_default()
    } else if t == 4 {
        comparison::status(a, w, comparison::short(content.height - 1))
    } else {
        let count = a.indices(t).len();
        let pos = (a.pane[t].pos + 1).min(count);
        let context = if a.pane[t].filter.is_empty() {
            format!("{} loaded", a.lists[t].len())
        } else {
            format!("{count}/{}", a.lists[t].len())
        };
        if a.read && count > 0 {
            let scroll = a.pane[t].scroll;
            let progress = if a.max_scroll == 0 {
                "All".into()
            } else if scroll == a.max_scroll {
                "End".into()
            } else {
                format!("{}%", 100 * scroll / a.max_scroll)
            };
            format!(
                "{pos}/{count}  ·  {progress}  ·  {}",
                if a.max_scroll == 0 {
                    "Tab List"
                } else {
                    "↑↓ Scroll"
                }
            )
        } else if w < 52 {
            format!("{context}  ·  R Refresh")
        } else {
            format!("{context}  ·  ↑↓ Choose  ·  R Refresh")
        }
    };
    let mut status = sub(r, r.height - 2, 1);
    if a.notice.is_empty() && a.errors[t].is_empty() && !a.busy[t] {
        let filter = &a.pane[t].filter;
        if !filter.is_empty() {
            let available = (w / 3).clamp(10, 38);
            let label = format!(" / {} × ", headline(filter, available - 6));
            let (left, button) = split(status, r.width - label.width() as u16);
            row(f, button, 0, label, style(ring()).bg(selection()).bold());
            a.targets.push((button, Target::ClearFilter));
            status = left;
            // Drop secondary hints as a unit, never half a shortcut.
            while info.width() + 2 > status.width as usize {
                let Some(i) = info.rfind("  ·  ") else { break };
                info.truncate(i);
            }
        }
        if info.width() + 16 < status.width as usize {
            info += "  ·  Read only";
        }
    }
    row(
        f,
        status,
        0,
        format!(" {info}"),
        style(if a.errors[t].is_empty() {
            dim()
        } else {
            ring()
        })
        .bg(card()),
    );
    controls::footer(f, r, a);
    if a.prompt.is_some() || a.help {
        overlay(f, r, a)
    }
}
fn overlay(f: &mut Frame, r: Rect, a: &mut Reader) {
    a.targets.clear();
    if a.help {
        controls::help(f, r, a);
        return;
    }
    let p = a.prompt.as_ref().unwrap();
    let copying = p.kind == 'c';
    let w = r.width.saturating_sub(4).min(if copying { 68 } else { 86 });
    let rows = if copying {
        a.copies.len().clamp(3, 14) as u16 + 4
    } else {
        22
    };
    // Keep the prompt stationary while the results contract below it.
    // Only request labels for one viewport, even on a large source file.
    let max_height = r.height.saturating_sub(2).min(rows);
    let count = max_height.saturating_sub(4) as usize;
    let mut start = p.pos.saturating_sub(count / 2);
    let (choices, counter) = if p.kind == 'l' {
        let ids = a.matching_indices(a.tab, &p.q);
        let n = ids.len();
        start = start.min(n.saturating_sub(count));
        (
            a.filter_choices(&ids, start, count),
            format!(" {}/{} ", (p.pos + 1).min(n), n),
        )
    } else {
        if copying {
            start = start.min(a.copies.len().saturating_sub(count));
        }
        (a.choices(start, count), String::new())
    };
    let h = choices.len().max(3) as u16 + 4;
    f.buffer_mut()
        .set_style(r, style(edge()).bg(bg()).remove_modifier(Modifier::BOLD));
    let area = Rect::new((r.width - w) / 2, (r.height - max_height) / 2, w, h);
    f.render_widget(Clear, area);
    let b = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .style(style(fg()).bg(card()))
        .border_style(style(ring()));
    let inner = b.inner(area);
    f.render_widget(b, area);
    let label = match p.kind {
        't' => "Find file",
        'f' => "Find in patch",
        'l' => "Filter",
        ':' => "Line",
        '@' => "Symbol",
        'g' => "Related",
        'c' => "Copy snippet",
        _ => "Find",
    };
    let (input, badge) = split(inner, inner.width.saturating_sub(counter.width() as u16));
    row(f, badge, 0, counter, style(lav()).bg(bar()));
    row(
        f,
        input,
        0,
        format!(
            " {label}  {}▏",
            tail(
                &p.q,
                (input.width as usize).saturating_sub(label.width() + 5)
            )
        ),
        style(ring()).bg(bar()),
    );
    if choices.is_empty() {
        row(
            f,
            inner,
            2,
            if a.busy[a.tab] || (p.kind == 'g' && a.busy[1..=3].contains(&true)) {
                " Loading…"
            } else if p.kind == 'l' {
                " No matches · Edit filter"
            } else {
                " No matches"
            },
            style(dim()),
        )
    }
    for (i, (_, text)) in choices.iter().enumerate() {
        a.targets
            .push((sub(inner, (i + 1) as u16, 1), Target::Choice(start + i)));
        let active = start + i == p.pos;
        row(
            f,
            inner,
            i + 1,
            format!(
                "{} {}",
                if active { "›" } else { " " },
                if p.kind == 't' || (p.kind == 'l' && a.tab == 4) {
                    tail(text, inner.width.saturating_sub(3) as usize)
                } else {
                    headline(text, inner.width.saturating_sub(3) as usize)
                }
            ),
            if active {
                style(fg()).bg(selection()).bold()
            } else {
                style(dim())
            },
        )
    }
    row(
        f,
        inner,
        inner.height as usize - 1,
        hints(if copying && inner.width < 35 {
            "↵ Copy|Esc Back"
        } else if inner.width < 35 {
            "↵ Open|Esc Cancel"
        } else if copying {
            "↑↓ Select|Enter Copy|Esc Cancel"
        } else {
            "↑↓ Select|Enter Open|Esc Cancel"
        }),
        style(dim()),
    );
}
