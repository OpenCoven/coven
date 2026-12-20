//! Cell geometry and truecolor surfaces. All coordinates are relative to the centered column.
//! The vertical clip permits partial cards when scrolling without clipping the input or header.
use super::{Action, Targets};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};
use unicode_width::UnicodeWidthStr;

pub(super) use crate::theme::collections::*;
pub fn width(s: &str) -> i32 {
    UnicodeWidthStr::width(s) as i32
}
pub struct Canvas<'a> {
    pub buf: &'a mut Buffer,
    pub targets: &'a mut Targets,
    pub left: i32,
    pub w: i32,
    pub h: i32,
    pub top: i32,
    pub end: i32,
}
impl Canvas<'_> {
    pub fn visible(&self, y: i32) -> bool {
        y >= self.top && y < self.end
    }
    pub fn hit(&mut self, x: i32, y: i32, w: i32, h: i32, a: Action) {
        let w = w.min(self.w - x);
        let hi = (y + h).min(self.end);
        let lo = y.max(self.top);
        if hi > lo && w > 0 && x >= 0 {
            self.targets.hits.push((
                Rect::new(
                    (x + self.left) as u16,
                    lo as u16,
                    w as u16,
                    (hi - lo) as u16,
                ),
                a,
            ));
        }
    }
    pub fn field(&mut self, x: i32, y: i32, visible: &str, full: &str) {
        if self.visible(y) && x >= 0 && x < self.w {
            let area = Rect::new((x + self.left) as u16, y as u16, (self.w - x) as u16, 1);
            self.targets
                .copy_map
                .value(self.left as u16, area, visible, full);
        }
    }
    pub fn put(&mut self, x: i32, y: i32, text: &str, fg: Color, bold: bool) {
        if self.visible(y) && x >= 0 && x < self.w {
            let mut style = Style::new().fg(fg);
            if bold {
                style = style.add_modifier(Modifier::BOLD)
            }
            self.buf.set_stringn(
                (x + self.left) as u16,
                y as u16,
                text,
                (self.w - x) as usize,
                style,
            );
        }
    }
    pub fn pixel(&mut self, x: i32, y: i32, c: char, fg: Color, bg: Color) {
        if self.visible(y) && x >= 0 && x < self.w {
            let p = &mut self.buf[((x + self.left) as u16, y as u16)];
            p.set_char(c).set_fg(fg).set_bg(bg);
            p.modifier = Modifier::empty();
        }
    }
    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, bg: Color) {
        for j in y.max(self.top)..(y + h).min(self.end) {
            for i in x.max(0)..(x + w).min(self.w) {
                self.pixel(i, j, ' ', INK, bg);
            }
        }
    }
    pub fn border(&mut self, x: i32, y: i32, w: i32, h: i32, color: Color) {
        if w >= 4
            && h >= 3
            && x >= 0
            && x + w <= self.w
            && self.visible(y)
            && self.visible(y + h - 1)
        {
            let matte = if x > 0 || self.left > 0 {
                self.buf[((self.left + x - 1) as u16, (y + 1) as u16)].bg
            } else {
                BG
            };
            self.targets.frames.push((
                Rect::new((self.left + x) as u16, y as u16, w as u16, h as u16),
                matte,
            ));
        }
        for dy in [0, h - 1] {
            self.put(
                x,
                y + dy,
                &format!(
                    "{}{}{}",
                    if dy == 0 { '╭' } else { '╰' },
                    "─".repeat((w - 2).max(0) as usize),
                    if dy == 0 { '╮' } else { '╯' }
                ),
                color,
                false,
            );
        }
        for row in y + 1..y + h - 1 {
            self.put(x, row, "│", color, false);
            self.put(x + w - 1, row, "│", color, false)
        }
    }
    pub fn cap(&mut self, x: i32, y: i32, key: &str) {
        self.fill(x, y, width(key) + 2, 1, SELECT);
        self.put(x + 1, y, key, INK, true)
    }
    pub fn button(&mut self, x: i32, y: i32, key: &str, label: &str, a: Action) -> i32 {
        self.cap(x, y, key);
        let mut n = width(key) + 2;
        if !label.is_empty() {
            self.put(x + n + 1, y, label, DIM, false);
            n += width(label) + 1;
        }
        self.hit(x, y, n, 1, a);
        x + n
    }
    pub fn selection(&mut self, yy: i32, w: i32, ht: i32, pad: i32) {
        for i in 0..w {
            let bg = mix(TINT, FADE, (i as f32 / w as f32).powf(1.65));
            self.fill(i, yy, 1, ht, bg);
            if pad == 1 {
                self.pixel(i, yy, '▄', bg, BG);
                self.pixel(i, yy + ht - 1, '▀', bg, BG);
            }
        }
        for j in pad..ht - pad {
            self.pixel(0, yy + j, '▎', LAV, TINT);
        }
    }
    pub fn dim(&mut self) {
        for c in &mut self.buf.content {
            c.fg = mix(SCRIM, c.fg, 0.24);
            c.bg = mix(SCRIM, c.bg, 0.24);
        }
    }
}

const DOTS: [u8; 8] = [1, 2, 4, 64, 8, 16, 32, 128];
fn braille(mask: u8) -> char {
    char::from_u32(0x2800 + mask as u32).unwrap()
}

/// Nine sine curves sampled on the terminal's 2 x 4 Braille lattice.
pub fn wave(c: &mut Canvas, x: i32, mid: i32, w: i32, phase: f32, busy: bool) {
    let mut field = vec![[0f32; 12]; (w * 2) as usize];
    for (i, col) in field.iter_mut().enumerate() {
        let t = i as f32 / (2 * w - 1) as f32;
        let env = (std::f32::consts::PI * t).sin();
        for strand in -4..=4 {
            let u = strand as f32;
            let v = 0.67 * (13. * t - phase * 1.7 + u * 0.36).sin()
                + 0.28 * (22. * t + phase * 1.3 - u * 0.34).sin()
                + u * 0.04;
            let yy = (5.45 + env * v * if busy { 5.6 } else { 4.65 })
                .round()
                .clamp(0., 11.) as usize;
            col[yy] += (0.25 + env * 0.75) * (1. - u.abs() * 0.13);
        }
    }
    for i in 0..w {
        for j in 0..3 {
            let mut bits = 0;
            let mut peak = 0f32;
            for (k, mask) in DOTS.iter().enumerate() {
                let a = field[i as usize * 2 + k / 4][j * 4 + k % 4];
                if a > 0. {
                    bits |= mask;
                    peak = peak.max(a)
                }
            }
            if bits != 0 {
                let t = (i as f32 + 0.5) / w as f32;
                let alpha =
                    (0.24 + 0.76 * (std::f32::consts::PI * t).sin()) * (0.49 + 0.23 * peak).min(1.);
                c.pixel(
                    x + i,
                    mid + j as i32 - 1,
                    braille(bits),
                    mix(BG, FOCUS, alpha),
                    BG,
                );
            }
        }
    }
}

/// Sample the engraving at its cubic control points.
/// Supersample crossings before quantizing them to dot luminance and graphite fill.
pub fn card(c: &mut Canvas, y: i32, h: i32) {
    let w = c.w;
    if h < 15 || w < 47 {
        c.fill(0, y, w, h, CARD);
        c.border(0, y, w, h, EDGE);
        return;
    }
    for j in 0..h {
        if !c.visible(y + j) {
            continue;
        }
        for i in 0..w {
            let t = i as f32 / w as f32;
            let light = (1. - ((1. - t) * 1.7).powi(2) - (j as f32 / 6.).powi(2)).max(0.);
            let bg = graphite(t, light);
            c.pixel(i, y + j, ' ', INK, bg);
        }
    }
    let n = (w * 45 / 100).max(14);
    let rows = (h - 2).min(5);
    for i in 0..n {
        let mut mask = [0u8; 5];
        let mut count = [0u16; 5];
        for col in 0..2 {
            let t = (2 * i + col) as f32 / (2 * n) as f32;
            let s = 1. - t;
            for j in 0..40 {
                let k = j as f32;
                let v = s * s * s * (15. + 2. * k)
                    + 3. * s * s * t * (-106. + 4. * k)
                    + 3. * s * t * t * (205. - 6. * k)
                    + t * t * t * (-32. + 3.5 * k);
                let p = ((v - 8.) * 20. / 108.).floor() as i32;
                if (0..rows * 4).contains(&p) {
                    count[(p / 4) as usize] += 1;
                    mask[(p / 4) as usize] |= DOTS[(4 * col + p % 4) as usize];
                }
            }
        }
        let x = w - n - 1 + i;
        for j in 0..rows as usize {
            let row = y + j as i32 + 1;
            if mask[j] != 0 && c.visible(row) {
                let base = c.buf[((c.left + x) as u16, row as u16)].bg;
                let lum = (i as f32 / n as f32).powf(1.8) * (0.23 + count[j] as f32 / 110.);
                c.pixel(x, row, braille(mask[j]), mix(base, ENGRAVING, lum), base);
            }
        }
    }
    // Taper the upper and lower edges into the surrounding graphite.
    for j in [y, y + h - 1] {
        for i in 0..w {
            c.pixel(i, j, ' ', INK, mix(BG, FADE, 0.38));
        }
    }
    c.border(0, y, w, h, CARD_EDGE);
}

// The artwork is authored in 24-bit dark mode. Resolve it at the terminal
// boundary, including the interpolated pixels between the main swatches.
pub(super) fn adapt(
    buf: &mut Buffer,
    mode: crate::theme::TerminalMode,
    appearance: crate::theme::Appearance,
) {
    use crate::theme::{Appearance, TerminalMode};
    if mode == TerminalMode::TrueColor && appearance == Appearance::Dark {
        return;
    }
    let map = |color| resolve(color, mode, appearance);
    for cell in &mut buf.content {
        if mode == TerminalMode::NoColor {
            if matches!(cell.symbol(), "▄" | "▀")
                || (matches!(cell.symbol().chars().next(), Some('⠁'..='⣿'))
                    && cell.bg != BG
                    && cell.fg != INK)
            {
                cell.set_symbol(" ");
            }
            if cell.bg == LAV {
                cell.modifier.insert(Modifier::REVERSED);
            }
        }
        cell.fg = map(cell.fg);
        cell.bg = map(cell.bg);
    }
}
