//! Review navigation. Draw directly into the frame so text selection and
//! pointer targets share the same offsets as the cells.
use super::{catalog::TABS, paint::*, Action, Collections};
use crossterm::event::KeyCode::{Esc, F};
use Action::Key;

const ICONS: [&str; 4] = ["◷", "◇", "✧", "◌"];
use crate::tui::chat::render::rail_controls as controls;
use ratatui::layout::Rect;
const RAIL_WIDTH: i32 = controls::WIDTH as i32;

fn control(c: &mut Canvas, x: i32, y: i32, width: u16, action: Action) {
    let r = Rect::new((c.left + x) as u16, y as u16, width, 3);
    controls::paint(c.buf, r, false);
    c.targets.frames.push((r, c.buf[(r.x - 1, r.y + 1)].bg));
    c.hit(x, y, width.into(), 3, action);
}

fn rail(c: &mut Canvas, tab: usize) {
    let y = c.top;
    let w = RAIL_WIDTH - 2;
    c.fill(0, y, RAIL_WIDTH, c.h, RAIL);
    control(c, 1, y + 1, controls::TOGGLE, Key(F(6)));
    control(c, 7, y + 1, controls::SELECTOR, Action::OpenMenu);
    c.put(9, y + 2, "coven", INK, true);
    c.put(w - 2, y + 2, "⌄", DIM, false);

    c.put(3, y + 5, "Workspace", HINT, false);
    for (i, title) in TABS.iter().enumerate() {
        let row = y + 7 + i as i32 * 3;
        let on = i == tab;
        if on {
            c.fill(1, row - 1, w, 3, CURRENT);
            c.border(1, row - 1, w, 3, TILE_EDGE);
        }
        let color = if on { LILAC } else { DIM };
        c.put(3, row, ICONS[i], color, on);
        c.put(5, row, title, color, on);
        c.cap(w - 3, row, &(i + 1).to_string());
        if on {
            c.put(w - 2, row, &(i + 1).to_string(), LILAC, true);
        }
        c.hit(1, row - 1, w, 3, Action::View(i));
    }
    c.put(
        2,
        c.end - 4,
        &"─".repeat((w - 2) as usize),
        SHELL_EDGE,
        false,
    );
    c.put(3, c.end - 2, "◌  Read only", HINT, false);
}

pub(super) fn layout(c: &mut Canvas, v: &Collections, phase: f32) -> i32 {
    let tab = v.page.tab;
    if c.w >= 128 && c.h >= 32 && !v.page.focus {
        if !v.collapsed {
            rail(c, tab);
            c.left += RAIL_WIDTH;
            c.w -= RAIL_WIDTH;
        }
        c.border(0, c.top, c.w, c.h, SHELL_EDGE);
        c.left += 2;
        c.w -= 4;
        c.top += 1;
        c.end -= 1;
        c.h -= 2;
        let y = c.top + 1;
        if v.collapsed {
            control(c, 0, y - 1, controls::TOGGLE, Key(F(6)));
        }
        let x = if v.collapsed { 7 } else { 1 };
        c.put(x, y, TABS[tab], INK, true);
        c.button(c.w - 8, y, ".", "Menu", Action::OpenMenu);
        let n = (c.w * 32 / 100).clamp(30, 48);
        let left = (c.w - n) / 2;
        ribbon(c, left, y - 1, n, phase, false);
        c.hit(left, y - 1, n, 3, Key(F(4)));
        c.put(0, y + 2, &"─".repeat(c.w as usize), SHELL_EDGE, false);
        return y + 3;
    }
    if c.w < 68 || c.h < 24 || v.page.focus {
        return super::catalog::header(c, &TABS, tab, phase);
    }
    let mut y = c.top + 1;
    if c.h >= 40 {
        let x = (c.w - 34) / 2;
        ribbon(c, x, c.top, 34, phase, false);
        c.hit(x, c.top, 34, 3, Key(F(4)));
        y += 4;
    }
    let span: i32 = TABS.iter().map(|s| width(s) + 6).sum();
    let gap = ((c.w - 9 - span) / 3).clamp(0, 6);
    let mut x = 0;
    for (i, title) in TABS.iter().enumerate() {
        let n = width(title) + 6;
        let active = i == tab;
        if active {
            c.fill(x, y - 1, n, 3, CURRENT);
            c.border(x, y - 1, n, 3, TILE_EDGE);
        }
        c.cap(x + 1, y, &(i + 1).to_string());
        c.put(x + 5, y, title, if active { LILAC } else { DIM }, active);
        c.hit(x, y - 1, n, 3, Action::View(i));
        x += n + gap;
    }
    c.button(c.w - 8, y, ".", "Menu", Action::OpenMenu);
    y + 2 + i32::from(c.h >= 40)
}

// Sample the supplied sine strands on the 2×4 dot lattice. The card
// ornament fades into the panel without changing its background color.
pub(super) fn ribbon(c: &mut Canvas, x: i32, y: i32, w: i32, t: f32, faint: bool) {
    let h = if faint { 5 } else { 3 };
    // Use both horizontal subpixels per cell. Keeping all thirteen strands
    // at the same column produces a broken outline at compact widths.
    for i in 0..w {
        let mut dots = [0u8; 5];
        for (side, masks) in [[1, 2, 4, 64], [8, 16, 32, 128]].into_iter().enumerate() {
            let u = (2 * i + side as i32) as f32 / (2 * w) as f32;
            let spread = 0.027 * (u * 6. + t).cos();
            for j in -6..=6 {
                let f = j as f32;
                let v = 0.5 + 0.2 * (u * 13. - t + f * 0.18).sin() + spread * f;
                let p = (v * h as f32 * 4.) as usize;
                dots[p / 4] |= masks[p % 4];
            }
        }
        let u = (i as f32 + 0.5) / w as f32;
        let amp = (u * std::f32::consts::PI).sin().powf(0.65);
        let fg = if faint {
            mix(CARD, TILE_EDGE, amp * 0.84)
        } else {
            mix(BG, LILAC, amp * 0.85)
        };
        for (k, d) in dots.into_iter().take(h).enumerate() {
            if d != 0 {
                c.pixel(
                    x + i,
                    y + k as i32,
                    char::from_u32(0x2800 + d as u32).unwrap(),
                    fg,
                    if faint { CARD } else { BG },
                );
            }
        }
    }
}

pub(super) fn menu(c: &mut Canvas, v: &Collections) {
    let anchor = c
        .targets
        .hits
        .iter()
        .rev()
        .find(|(_, a)| matches!(a, Action::OpenMenu))
        .map_or(c.top, |(r, _)| i32::from(r.bottom()));
    c.targets.hits.clear();
    c.targets.hits.push((c.buf.area, Key(Esc)));
    let w = 24.min(c.w);
    let x = c.w - w;
    let y = anchor.min(c.end - 6).max(c.top);
    c.fill(x, y, w, 6, CARD);
    c.border(x, y, w, 6, EDGE);
    for (i, label) in TABS.iter().enumerate() {
        let row = y + 1 + i as i32;
        if i == v.menu_idx {
            c.fill(x + 1, row, w - 2, 1, CURRENT);
        }
        c.put(x + 2, row, ICONS[i], LILAC, false);
        c.put(
            x + 5,
            row,
            label,
            if i == v.menu_idx { LILAC } else { INK },
            i == v.page.tab,
        );
        c.cap(x + w - 5, row, &(i + 1).to_string());
        c.hit(x + 1, row, w - 2, 1, Action::Menu(i));
    }
}
