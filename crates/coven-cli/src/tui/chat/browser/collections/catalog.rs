//! Fixed-cell geometry shared by the collection views.
use super::{
    paint::*,
    Action::{self, Key},
    Collections, Row, Sheet, Targets,
};
use crossterm::event::KeyCode::*;
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use unicode_segmentation::UnicodeSegmentation;
pub(super) const TABS: [&str; 6] = [
    "Sessions",
    "Providers",
    "Accounts",
    "Familiars",
    "Harnesses",
    "Chats",
];
const HEADINGS: [&str; 6] = [
    "Recent sessions",
    "Model providers",
    "Sign-in profiles",
    "Your familiars",
    "Local harnesses",
    "Project chats",
];
const HINTS: [&str; 6] = [
    "Search by title, familiar, harness, or state…",
    "Search by provider or harness…",
    "Search by provider, harness, or sign-in method…",
    "Search by name, revision, or recent work…",
    "Search by harness, provider, or availability…",
    "Search chats in this directory…",
];
fn tone(s: &str) -> Color {
    match s {
        "Running" | "Active" | "Installed" => GREEN,
        "Killed" | "Failed" => ROSE,
        "Unknown" | "Experimental" | "Not found" | "Unavailable" => AMBER,
        "Completed" | "Idle" => DIM,
        _ => FOCUS,
    }
}
fn crop(s: &str, w: i32) -> String {
    if w <= 0 {
        return String::new();
    }
    if width(s) <= w {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut left = w - 1;
    for g in s.graphemes(true) {
        left -= width(g);
        if left < 0 {
            break;
        }
        out.push_str(g)
    }
    out.push('…');
    out
}
fn line(c: &mut Canvas, x: i32, y: i32, w: i32, col: Color) {
    c.put(x, y, &"─".repeat(w.max(0) as usize), col, false);
}
fn command(c: &mut Canvas, x: i32, y: i32, label: &str, act: Action) {
    let n = width(label) + 2;
    c.fill(x, y, n, 1, LAV);
    c.put(x + 1, y, label, DARK, true);
    c.hit(x, y, n, 1, act)
}
pub(super) fn render(v: &Collections, phase: f32, r: Rect, b: &mut Buffer, targets: &mut Targets) {
    let w = i32::from(r.width);
    let h = i32::from(r.height);
    let mut c = Canvas {
        buf: b,
        targets,
        left: i32::from(r.x),
        w,
        h,
        top: i32::from(r.y),
        end: i32::from(r.bottom()),
    };
    let y = header(&mut c, v, phase);
    let rows = v.rows();
    let f = footer(&mut c, v, rows.is_empty());
    let area = f - y;
    let detail = v.page.review || v.page.focus;
    let split = w >= 84 && area >= 13 && !detail && !rows.is_empty();
    let stack = !split && !detail && area >= 22 && !rows.is_empty();
    let gap = if w >= 94 { 3 } else { 2 };
    let list_w = if split { w * 39 / 100 } else { w };
    let list_h = if stack {
        (area / 2).clamp(12, 17)
    } else {
        area
    };
    if !detail || rows.is_empty() {
        listing(&mut c, v, &rows, y, list_w, list_h);
    }
    if let Some(row) = rows.get(v.cursor().pos) {
        if detail || split || stack {
            let shift = if split { list_w + gap } else { 0 };
            let dy = if stack { list_h + 1 } else { 0 };
            let ow = c.w;
            c.left += shift;
            c.w -= shift;
            inspector(&mut c, v, row, y + dy, area - dy);
            c.left -= shift;
            c.w = ow;
        }
    }
    if v.sheet != Sheet::None {
        sheet(&mut c, v);
    }
}
fn header(c: &mut Canvas, v: &Collections, phase: f32) -> i32 {
    let w = c.w;
    let tiny = c.h < 19;
    let roomy = c.h >= 33;
    // Only the wave sits above the navigation. Give short panes the row back.
    let tab_y = if tiny {
        c.top
    } else {
        let mid = c.top + if roomy { 2 } else { 1 };
        let n = (w * 31 / 100).clamp(16, 48);
        let left = (w - n) / 2;
        wave(c, left, mid, n, phase, false);
        c.hit(left, mid - 1, n, 3, Key(F(4)));
        mid + if roomy { 3 } else { 2 }
    };
    let tab = v.page.tab;
    if !tiny {
        line(c, 0, tab_y + 1, w, EDGE);
    }
    let tabs_width: i32 = TABS.iter().map(|s| width(s) + 4).sum();
    let gaps = TABS.len() as i32 - 1;
    if w >= tabs_width + gaps + 9 {
        let mut pos = 0;
        let gap = ((w - 9 - tabs_width) / gaps).clamp(1, 7);
        for (idx, label) in TABS.iter().enumerate() {
            let active = tab == idx;
            let n = width(label) + 4;
            if active {
                command(c, pos, tab_y, &(idx + 1).to_string(), Action::View(idx));
                if !tiny {
                    line(c, pos, tab_y + 1, n, LAV);
                }
            } else {
                c.cap(pos, tab_y, &(idx + 1).to_string());
            }
            c.put(
                pos + 4,
                tab_y,
                label,
                if active { FOCUS } else { DIM },
                active,
            );
            c.hit(pos, tab_y, n, if tiny { 1 } else { 2 }, Action::View(idx));
            pos += n + gap;
        }
    } else {
        command(c, 0, tab_y, &(tab + 1).to_string(), Action::View(tab));
        c.put(4, tab_y, TABS[tab], FOCUS, true);
        c.hit(3, tab_y, 11, 1, Action::OpenMenu);
        if !tiny {
            line(c, 0, tab_y + 1, 4 + width(TABS[tab]), LAV);
        }
        if w >= 47 {
            c.button(w - 23, tab_y, "Tab", "Switch", Key(Tab));
        } else {
            c.button(w - 15, tab_y, "Tab", "", Key(Tab));
        }
    }
    c.button(w - 8, tab_y, ".", "Menu", Action::OpenMenu);
    tab_y
        + if tiny {
            1
        } else if roomy {
            3
        } else {
            2
        }
}
fn listing(c: &mut Canvas, v: &Collections, rows: &[Row], y: i32, w: i32, h: i32) {
    let idx = v.cursor().pos;
    let tab = v.page.tab;
    let header = i32::from(h >= 6) + i32::from(h >= 12) + i32::from(h >= 22);
    let count = format!(
        "{} / {}",
        if rows.is_empty() { 0 } else { idx + 1 },
        rows.len()
    );
    let base = y + i32::from(h >= 22);
    if header > 0 {
        let heading = if v.data.tabs[tab].len() >= super::records::LIMIT && w >= 32 {
            format!("{} · {} max", HEADINGS[tab], super::records::LIMIT)
        } else {
            HEADINGS[tab].into()
        };
        c.put(1, base, &crop(&heading, w - width(&count) - 3), INK, true);
        c.put(w - width(&count) - 1, base, &count, HINT, false);
    }
    if rows.is_empty() {
        let t = y + h / 2 - 1;
        let (label, desc) = if v.loading {
            ("Reading records…", "")
        } else if let Some(error) = v.data.errors[tab] {
            (error, "R to retry")
        } else if !v.cursor().query.is_empty() {
            (
                "No matches",
                if v.search.is_some() {
                    "Edit your search or press Esc."
                } else {
                    "Esc to clear your search."
                },
            )
        } else {
            (
                [
                    "No sessions yet",
                    "No providers",
                    "No sign-in profiles",
                    "No familiars yet",
                    "No harnesses",
                    "No chats in this directory",
                ][tab],
                "R to refresh",
            )
        };
        let label = crop(label, w - 2);
        c.put((w - width(&label)) / 2, t, &label, INK, true);
        c.put((w - width(desc)) / 2, t + 1, desc, DIM, false);
        return;
    }
    let available = h - header;
    let max_rows = rows.len() as i32;
    let step = if available >= 4 * max_rows - 1 || available >= 22 {
        4
    } else if available >= max_rows * 3 - 1 || available >= 9 {
        3
    } else if available >= 7 {
        2
    } else {
        1
    };
    let extra = i32::from(step >= 3);
    let shown = ((available + extra) / step).clamp(1, max_rows) as usize;
    let start = (idx + 1).saturating_sub(shown);
    for (n, row) in rows.iter().enumerate().skip(start).take(shown) {
        let yy = y + header + (n - start) as i32 * step;
        let on = n == idx;
        let pad = i32::from(step == 4 && available >= 4 * shown as i32);
        let row_y = yy + pad;
        let ht = if step == 1 { 1 } else { 2 + 2 * pad };
        if on {
            for i in 0..w {
                let bg = mix(TINT, FADE, (i as f32 / w as f32).powf(1.65));
                c.fill(i, yy, 1, ht, bg);
                if pad == 1 {
                    c.pixel(i, yy, '▄', bg, BG);
                    c.pixel(i, yy + ht - 1, '▀', bg, BG);
                }
            }
            for j in pad..ht - pad {
                c.pixel(0, yy + j, '▎', LAV, TINT);
            }
        }
        let marker = match row.status.as_str() {
            "Completed" | "Idle" => "○",
            "Killed" => "×",
            _ => "●",
        };
        let col = tone(row.status.as_str());
        c.put(2, row_y, marker, col, false);
        let end = if row.time.is_empty() || step == 1 {
            row.status.as_str()
        } else {
            row.time.as_str()
        };
        let end = crop(end, w / 2 - 1);
        let end = end.as_str();
        let n_title = w - 6 - width(end) - 1;
        let title = crop(&row.title, n_title);
        c.field(5, row_y, &title, &row.title);
        c.field(w - 1 - width(end), row_y, end, end);
        c.put(5, row_y, &title, if on { INK } else { ROW_TEXT }, on);
        c.put(
            w - 1 - width(end),
            row_y,
            end,
            if end == row.status.as_str() {
                col
            } else {
                HINT
            },
            false,
        );
        if step > 1 {
            let mut limit = w - 6;
            if !row.time.is_empty() {
                let state = crop(&row.status, w / 2 - 1);
                c.field(w - 1 - width(&state), row_y + 1, &state, &row.status);
                c.put(w - 1 - width(&state), row_y + 1, &state, col, false);
                limit -= width(&state) + 2;
            }
            let subtitle = crop(&row.subtitle, limit);
            c.field(5, row_y + 1, &subtitle, &row.subtitle);
            c.put(5, row_y + 1, &subtitle, if on { DIM } else { HINT }, false);
        }
        c.hit(0, yy, w, ht, Action::Row(n));
    }
}
fn footer(c: &mut Canvas, v: &Collections, empty: bool) -> i32 {
    let h = if c.h >= 36 {
        5
    } else if c.h >= 18 {
        3
    } else {
        2
    };
    let y = c.end - h;
    let w = c.w;
    let tab = v.page.tab;
    let ty = y + h / 2;
    let editing = v.search.is_some();
    let review = v.page.review;
    let mut pos = 2;
    let error = v.data.errors[tab];
    let label = if v.loading {
        "Reading…"
    } else if let Some(error) = error {
        if width(error) + 23 < w {
            error
        } else {
            "Unavailable"
        }
    } else {
        "Read only"
    };
    let end = w - width(label) - 4;
    if h > 2 {
        c.border(0, y, w, h, if editing { FOCUS } else { LAV });
    } else {
        line(c, 0, y, w, EDGE);
    }
    let mut cap = |k: &str, s: &str, act: Action| {
        let n = width(k) + width(s) + 5;
        if pos + n <= end {
            c.fill(pos, y, n, 1, BG);
            c.button(pos + 1, y, k, s, act);
            pos += n;
        }
    };
    if review {
        cap("Esc", "Back", Key(Esc));
        cap("↑↓", "Scroll", Key(Down));
        if v.current().and_then(|r| v.related(r)).is_some() {
            cap("→", "Related", Key(Right));
        }
    } else if editing {
        cap("Esc", "Cancel", Key(Esc));
        cap("↑↓", "Select", Key(Down));
        cap("Del", "Clear", Key(Delete));
    } else {
        cap("/", "Search", Action::Search);
        if v.has_back() {
            cap("←", "Back", Key(Left));
        }
        cap("↑↓", "Select", Key(Down));
        if w >= 82 {
            cap("Tab", "Switch", Key(Tab));
        }
        cap("R", "Refresh", Key(Char('r')));
        if !v.cursor().query.is_empty() {
            cap("Esc", "Clear", Key(Esc));
        }
    }
    c.fill(end, y, w - end - 2, 1, BG);
    c.put(
        end + 1,
        y,
        label,
        if error.is_some() { AMBER } else { HINT },
        false,
    );
    let button = if review {
        "↵ Back"
    } else if editing {
        "↵ Apply"
    } else if empty {
        if v.cursor().query.is_empty() {
            "R Refresh"
        } else {
            "Clear"
        }
    } else if tab == super::CHATS {
        "↵ Read"
    } else if tab == 0 {
        "↵ Review"
    } else {
        "↵ Inspect"
    };
    let bx = w - width(button) - 4;
    let avail = bx - 5;
    let q = &v.cursor().query;
    c.put(2, ty, "›", if editing { FOCUS } else { DIM }, true);
    if review {
        let title = if tab == 0 {
            "Session review"
        } else {
            HEADINGS[tab]
        };
        c.put(
            4,
            ty,
            &crop(&format!("{title} · Read only"), avail),
            DIM,
            false,
        );
    } else if q.is_empty() {
        let placeholder = if avail < width(HINTS[tab]) {
            format!("Search {}…", TABS[tab].to_lowercase())
        } else {
            HINTS[tab].to_owned()
        };
        c.put(4, ty, &crop(&placeholder, avail), HINT, false);
        if editing {
            c.pixel(3, ty, '▕', FOCUS, BG);
        }
    } else {
        let mut start = 0;
        for (i, _) in q.grapheme_indices(true) {
            start = i;
            if width(&q[i..]) < avail - 1 {
                break;
            }
        }
        if start > 0 {
            c.put(3, ty, "…", HINT, false);
        }
        c.put(4, ty, &q[start..], INK, false);
        if editing {
            c.pixel(4 + width(&q[start..]), ty, ' ', INK, LAV);
        }
    }
    if !review {
        c.hit(1, y + 1, bx - 1, h - 1, Action::Search);
    }
    command(
        c,
        bx,
        ty,
        button,
        Key(if empty && !editing {
            if q.is_empty() {
                Char('r')
            } else {
                Esc
            }
        } else {
            Enter
        }),
    );
    y - i32::from(c.h >= 30)
}

struct Entry {
    full: Option<std::sync::Arc<str>>,
    x: i32,
    s: String,
    fg: Color,
    bold: bool,
}
fn pair(lines: &mut Vec<Vec<Entry>>, x: i32, available: i32, k: &str, value: &str, original: &str) {
    let full: std::sync::Arc<str> = original.into();
    let label_w = if available >= 36 { 14 } else { 13 };
    for (i, s) in textwrap::wrap(
        value,
        textwrap::Options::new((available - label_w).max(1) as usize)
            .word_splitter(textwrap::WordSplitter::NoHyphenation),
    )
    .iter()
    .enumerate()
    {
        let mut row = vec![];
        if i == 0 {
            row.push(Entry {
                full: None,
                x,
                s: crop(k, label_w - 1),
                fg: HINT,
                bold: false,
            });
        }
        row.push(Entry {
            full: Some(full.clone()),
            x: x + label_w,
            s: s.to_string(),
            fg: if k == "Session ID" { DIM } else { INK },
            bold: false,
        });
        lines.push(row);
    }
}
fn paragraph(lines: &mut Vec<Vec<Entry>>, x: i32, n: i32, key: &str, val: &str) {
    lines.push(vec![Entry {
        full: None,
        x,
        s: crop(key, n),
        fg: FOCUS,
        bold: true,
    }]);
    for s in textwrap::wrap(
        val,
        textwrap::Options::new(n.max(1) as usize)
            .word_splitter(textwrap::WordSplitter::NoHyphenation),
    ) {
        lines.push(vec![Entry {
            full: Some(val.into()),
            x,
            s: s.to_string(),
            fg: if s.starts_with('+') { GREEN } else { INK },
            bold: false,
        }]);
    }
}
fn inspector(c: &mut Canvas, v: &Collections, row: Row, y: i32, h: i32) {
    let w = c.w;
    c.targets.detail = Some(Rect::new(c.left as u16, y as u16, w as u16, h as u16));
    let roomy = h >= 24;
    let condensed = h < 13;
    let review = v.page.review;
    let tab = v.page.tab;
    let x = if w >= 57 { 4 } else { 2 };
    let avail = w - 2 * x;
    let related = v.related(row);
    if h < 8 {
        c.field(1, y, &crop(&row.title, w - 2), &row.title);
        c.put(1, y, &crop(row.title.as_str(), w - 2), INK, true);
        let mut lines = vec![];
        if review {
            for &(k, ref s) in &row.body {
                paragraph(&mut lines, 1, w - 2, k, s);
            }
        } else {
            paragraph(&mut lines, 1, w - 2, row.quote.0, row.quote.1.as_str());
        }
        for &(k, ref s) in &row.meta {
            pair(&mut lines, 1, w - 2, k, s, s);
        }
        print_lines(c, v, &lines, y + 1, h - 1, None);
        return;
    }
    if h >= 15 && w >= 47 {
        card(c, y, h);
    } else {
        c.fill(0, y, w, h, CARD);
        c.border(0, y, w, h, EDGE);
    }
    let iy = y + if roomy { 2 } else { 1 };
    let mark = if tab == 0 {
        row.byline.as_str()
    } else {
        row.title.as_str()
    };
    let note = if tab != 0 {
        row.byline.as_str()
    } else if row.meta.get(1).is_some_and(|(_, s)| s == "Unbound") {
        "Unbound"
    } else {
        row.meta.first().map_or("", |(_, s)| s.as_str())
    };
    let mut title_y = iy;
    let mut next;
    if condensed {
        let state = crop(&row.status, avail / 2);
        c.field(
            x,
            iy,
            &crop(&row.title, avail - width(&state) - 2),
            &row.title,
        );
        c.field(w - x - width(&state), iy, &state, &row.status);
        c.put(
            x,
            iy,
            &crop(row.title.as_str(), avail - width(&state) - 2),
            INK,
            true,
        );
        c.put(
            w - x - width(&state),
            iy,
            &state,
            tone(row.status.as_str()),
            false,
        );
        next = iy + 1;
    } else {
        c.fill(x, iy, 3, 1, MARK);
        c.put(x + 1, iy, row.mark.as_str(), INK, true);
        c.put(x + 3, iy, "•", LAV, true);
        c.field(x + 5, iy, &crop(mark, avail - 5), mark);
        c.put(x + 5, iy, &crop(mark, avail - 5), INK, true);
        let extra = x + 7 + width(mark);
        if extra + width(note) < w - x && (w < 47 || extra + width(note) < w * 67 / 100 || !roomy) {
            c.field(extra, iy, note, note);
            c.put(extra, iy, note, HINT, false);
        }
        title_y += if roomy { 2 } else { 1 };
        if tab == 0 {
            c.field(x, title_y, &crop(&row.title, avail), &row.title);
            c.put(x, title_y, &crop(row.title.as_str(), avail), INK, true);
            title_y += 1;
        }
        let status = crop(&format!("● {}", row.status), avail);
        c.field(x + 2, title_y, status.trim_start_matches("● "), &row.status);
        c.put(x, title_y, &status, tone(row.status.as_str()), false);
        let detail = if tab == 0 && !row.time.is_empty() {
            format!(" · {}", row.time.as_str())
        } else {
            format!(" · {}", row.subtitle.as_str())
        };
        let value = detail.trim_start_matches(" · ");
        c.field(
            x + width(&status) + 3,
            title_y,
            &crop(value, avail - width(&status) - 3),
            value,
        );
        c.put(
            x + width(&status),
            title_y,
            &crop(&detail, avail - width(&status)),
            DIM,
            false,
        );
        next = title_y + if roomy { 2 } else { 1 };
    }
    let bottom = y + h - if roomy { 3 } else { 2 };
    let mut end = bottom;
    if h >= 15 {
        line(c, x, bottom - 1, avail, EDGE);
        end -= 1;
    }
    let link = related.map(|(tab, idx)| {
        if tab == 0 {
            "View session".to_string()
        } else {
            format!("View {}", v.data.tabs[tab][idx].title)
        }
    });
    let link = crop(link.as_deref().unwrap_or(""), avail - 5);
    let lx = w - x - width(&link) - 4;
    if lx - x >= 12 {
        c.put(x, bottom, "Read only", HINT, false);
    }
    if v.search.is_some() {
        c.put(w - x - 9, bottom, "Filtering", LAV, false);
    } else if related.is_some() {
        c.button(lx, bottom, "→", &link, Action::Related);
    }
    let mut lines = vec![];
    if !review && h >= 19 {
        let quote_width = avail - 6;
        let quote_text = crop(row.quote.1.as_str(), quote_width * 2 - 4);
        let mut quote = textwrap::wrap(&quote_text, quote_width as usize);
        if quote.len() > 2 {
            quote.truncate(2);
            let last = format!("{}…", quote[1]);
            quote[1] = crop(&last, quote_width).into();
        }
        let quote_h = quote.len() as i32 + if roomy { 4 } else { 3 };
        c.fill(x, next, avail, quote_h, RECESSED);
        c.border(x, next, avail, quote_h, EDGE);
        let label = crop(row.quote.0, quote_width);
        c.put(x + 3, next + 1, &label, LAV, true);
        for (i, s) in quote.iter().enumerate() {
            c.field(
                x + 3,
                next + if roomy { 3 } else { 2 } + i as i32,
                s,
                &row.quote.1,
            );
            c.put(
                x + 3,
                next + if roomy { 3 } else { 2 } + i as i32,
                s,
                INK,
                false,
            );
        }
        next += quote_h + i32::from(roomy);
    } else if review {
        for &(k, ref s) in &row.body {
            paragraph(&mut lines, x, avail, k, s);
            lines.push(vec![]);
        }
    } else {
        paragraph(&mut lines, x, avail, row.quote.0, row.quote.1.as_str());
        lines.push(vec![]);
    }
    // Scroll the inset as part of the record. A short pane keeps the tint but
    // gives the two border rows back to the text.
    let space = end - next - lines.len() as i32;
    let framed = (review || space >= 6) && avail >= 32;
    let inset = if framed {
        if avail >= 40 {
            3
        } else {
            2
        }
    } else {
        1
    };
    let inner = avail - inset * 2;
    let mut meta = vec![];
    for &(k, ref s) in &row.meta {
        if !review
            && tab == 0
            && k == "Harness"
            && h >= 13
            && w >= 57
            && (s == &row.byline || x + 7 + width(mark) + width(note) < w * 67 / 100)
        {
            continue;
        }
        let label_w = if inner >= 36 { 14 } else { 13 };
        let n = inner - label_w;
        let value = if !review && !v.page.focus && k == "Session ID" {
            s.chars().take(8).collect::<String>()
        } else if !review && !v.page.focus && width(s) > n {
            let tail = if matches!(k, "Root" | "Revision" | "Project") && n >= 14 {
                let mut suffix = String::new();
                for g in s.graphemes(true).rev() {
                    if width(&suffix) + width(g) > 6 {
                        break;
                    }
                    suffix.insert_str(0, g)
                }
                suffix
            } else {
                String::new()
            };
            format!("{}{tail}", crop(s, n - width(&tail)))
        } else {
            s.to_owned()
        };
        pair(&mut meta, x + inset, inner, k, &value, s);
    }
    let border_rows = i32::from(framed) * 2;
    let step = if space >= meta.len() as i32 * 2 - 1 + border_rows && roomy {
        2
    } else {
        1
    };
    let start = lines.len();
    if framed {
        lines.push(vec![]);
    }
    for (i, r) in meta.into_iter().enumerate() {
        if i > 0 && step == 2 {
            lines.push(vec![]);
        }
        lines.push(r);
    }
    if framed {
        lines.push(vec![]);
    }
    print_lines(c, v, &lines, next, end - next, Some((start, x, framed)));
}
fn print_lines(
    c: &mut Canvas,
    v: &Collections,
    lines: &[Vec<Entry>],
    y: i32,
    h: i32,
    metadata: Option<(usize, i32, bool)>,
) {
    let count = h.max(0) as usize;
    let limit = lines.len().saturating_sub(count);
    c.targets.detail_limit = limit;
    let start = v.page.scroll.min(limit);
    if let Some((offset, x, framed)) = metadata {
        let top = c.top;
        let end = c.end;
        c.top = y.max(top);
        c.end = (y + h).min(end);
        let py = y + offset as i32 - start as i32;
        let height = (lines.len() - offset) as i32;
        let w = c.w - 2 * x;
        c.fill(x, py, w, height, METADATA);
        if framed {
            c.border(x, py, w, height, METADATA_BORDER);
        }
        c.top = top;
        c.end = end;
    }
    for (i, row) in lines.iter().skip(start).take(count).enumerate() {
        for e in row {
            c.field(e.x, y + i as i32, &e.s, e.full.as_deref().unwrap_or(&e.s));
            c.put(e.x, y + i as i32, &e.s, e.fg, e.bold);
        }
    }
    if count != 0 && limit != 0 {
        let t = (start as i32 * (h - 1)) / limit as i32;
        for i in 0..h {
            c.put(
                c.w - 1,
                y + i,
                if t == i { "┃" } else { "│" },
                if t == i { LAV } else { TRACK },
                false,
            );
        }
    }
}
fn sheet(c: &mut Canvas, v: &Collections) {
    c.dim();
    c.targets.hits.clear();
    let menu = v.sheet == Sheet::Menu;
    let w = c.w.min(if menu { 56 } else { 68 });
    let h = c.h.min(if menu { 21 } else { 23 });
    let x = (c.w - w) / 2;
    let y = c.top + (c.h - h) / 2;
    c.fill(x, y, w, h, CARD);
    c.border(x, y, w, h, SHEET_EDGE);
    c.put(
        x + 2,
        y + 1,
        if menu { "Go to" } else { "Keyboard shortcuts" },
        INK,
        true,
    );
    c.button(x + w - 7, y + 1, "Esc", "", Key(Esc));
    let start = y + if h >= 16 { 4 } else { 3 };
    if menu {
        let step = if h >= 21 { 2 } else { 1 };
        let visible = ((y + h - 3 - start) / step + 1).max(1) as usize;
        let skip = (v.menu_idx + 1).saturating_sub(visible);
        for (i, title) in TABS
            .into_iter()
            .chain(["Live chat", "Project browser"])
            .enumerate()
            .skip(skip)
            .take(visible)
        {
            let yy = start + (i - skip) as i32 * step;
            if v.menu_idx == i {
                c.fill(x + 1, yy, w - 2, 1, TINT);
                c.put(x + 2, yy, "›", FOCUS, true);
            }
            let k = if i == TABS.len() + 1 {
                "0".into()
            } else if i == TABS.len() {
                "F2".into()
            } else {
                (i + 1).to_string()
            };
            c.cap(x + 4, yy, &k);
            c.put(
                x + 10,
                yy,
                title,
                if v.menu_idx == i { INK } else { DIM },
                v.menu_idx == i,
            );
            if i == v.page.tab {
                c.put(x + w - 10, yy, "Current", LAV, false);
            }
            c.hit(x + 1, yy, w - 2, 1, Action::Menu(i));
        }
        c.put(x + 3, y + h - 2, "↑↓  Select    ↵  Open", HINT, false);
    } else {
        let entries = [
            ("Tab", "Next view", "Shift Tab", "Previous view"),
            ("↑↓", "Select row", "Enter", "Inspect / back"),
            ("/", "Search", "Esc", "Back / cancel"),
            ("→", "Related", "←", "Return"),
            ("< >", "Scroll", "R", "Refresh"),
            ("F2", "Chat", ".", "Go to"),
            (
                "F8",
                "Focus",
                "F4",
                if v.paused { "Play wave" } else { "Pause wave" },
            ),
        ];
        let step = if h >= 20 { 2 } else { 1 };
        for (i, (key, name, k, s)) in entries.into_iter().enumerate() {
            let yy = start + step * i as i32;
            if w < 56 {
                let (short, desc) = [
                    ("Tab", "Switch view"),
                    ("↑↓", "Select row"),
                    ("Enter", "Inspect or return"),
                    ("/", "Search"),
                    ("→ ←", "Follow or return"),
                    ("F2", "Chat"),
                    ("F8", "Focus"),
                ][i];
                c.cap(x + 2, yy, short);
                c.put(x + 11, yy, desc, DIM, false);
            } else {
                c.cap(x + 3, yy, key);
                c.put(x + 11, yy, name, DIM, false);
                c.cap(x + w / 2 - 2, yy, k);
                c.put(x + w / 2 + 10, yy, &crop(s, w / 2 - 12), DIM, false);
            }
        }
        if h >= 18 {
            line(c, x + 2, y + h - 5, w - 4, EDGE);
            c.put(
                x + 3,
                y + h - 3,
                &crop("0  Project browser    Ctrl+D  Quit", w - 6),
                HINT,
                false,
            );
        }
    }
}
