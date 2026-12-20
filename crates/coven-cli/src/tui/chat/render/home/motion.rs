//! Coven Home's 2 × 4 Braille animation lattice. Time is supplied by the
//! caller, so pause, redraw, and test frames don't require another timer.
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::f32::consts::{PI, TAU};

pub(in crate::tui::chat::render) const DOTS: [u8; 8] = [1, 2, 4, 64, 8, 16, 32, 128];
const CROWN: &[u8; 228 * 176] = include_bytes!("crown.dots");
use crate::theme::home::{interpolate as mix, rgb, BG as CHARCOAL, INK, LAV as LAVENDER};

// Preserve any ambient wash already painted under the dots.
fn pixel(buf: &mut Buffer, x: u16, y: u16, glyph: char, tint: Color, opacity: f32) {
    let cell = &mut buf[(x, y)];
    let bg = rgb(cell.bg, CHARCOAL);
    cell.set_char(glyph)
        .set_bg(bg)
        .set_fg(mix(bg, tint, opacity));
}

pub(in crate::tui::chat::render) fn braille(mask: u8) -> char {
    // All 256 bit patterns are defined in Unicode's Braille block.
    char::from_u32(0x2800 + u32::from(mask)).unwrap_or(' ')
}

fn column(i: usize, count: usize, phase: f32, busy: bool, motif: usize) -> [f32; 12] {
    let mut col = [0.; 12];
    let t = i as f32 / (count - 1) as f32;
    let env = (PI * t).sin().max(0.);
    match motif {
        1 => {
            let angle = t * 13. - phase * 1.45;
            let radius = 4.45 * env.sqrt();
            for sign in [-1., 1.] {
                let y = 5.5 + sign * radius * angle.sin();
                let j = y.round() as usize;
                col[j] += 1.55 + sign * angle.cos() * 0.8;
                if i.is_multiple_of(4) {
                    for (k, dot) in col[..j].iter_mut().enumerate() {
                        if k as f32 > 11. - y {
                            *dot += 0.28;
                        }
                    }
                }
            }
        }
        2 => {
            let u = 2. * t - 1.;
            for ring in 0..3 {
                let p = phase * 0.72 + ring as f32 * TAU / 3.;
                let half = 0.45 + 0.5 * p.cos().abs();
                if u.abs() > half {
                    continue;
                }
                let q = u / half;
                let b = (1. - q * q).sqrt();
                for side in [-1., 1.] {
                    let y = 5.5 + q * 3.9 * p.sin() + side * b * (1.3 + 2.35 * p.cos().abs());
                    let glint = (q * p.cos() + side * b * p.sin()).max(0.).powi(18);
                    let j = y.round().clamp(0., 11.) as usize;
                    col[j] += 0.8 + 2.2 * glint;
                    if glint > 0.83 {
                        col[j.saturating_sub(1)] += 1.5;
                        col[(j + 1).min(11)] += 1.5;
                    }
                }
            }
        }
        _ => {
            for strand in -4..=4 {
                let u = strand as f32;
                let v = 0.67 * (13. * t - phase * 1.7 + u * 0.36).sin()
                    + 0.28 * (22. * t + phase * 1.3 - u * 0.34).sin()
                    + u * 0.04;
                let j = (5.45 + env * v * if busy { 5.6 } else { 4.65 })
                    .round()
                    .clamp(0., 11.) as usize;
                col[j] += (0.25 + env * 0.75) * (1. - u.abs() * 0.13);
            }
        }
    }
    col
}

/// Wave, Helix, and Orbit, with the original fading rules and diamond caps.
pub(super) fn signal(
    buf: &mut Buffer,
    area: Rect,
    phase: f32,
    busy: bool,
    tone: Color,
    motif: usize,
) {
    let area = area.intersection(buf.area);
    if area.height < 3 || area.width < 4 {
        return;
    }
    let tone = rgb(tone, LAVENDER);
    let n = (u32::from(area.width) * 32 / 100).clamp(10, 46) as u16;
    let n = n.min(area.width);
    let margin = (area.width - n) / 2;
    let x = area.x + margin;
    let mid = area.y + area.height / 2;
    let span = margin.saturating_sub(9).min(32);
    if span >= 5 {
        let left = x - 3;
        let right = x + n + 2;
        for point in [left, right] {
            pixel(buf, point, mid, '✧', tone, 1.);
        }
        for i in 1..=span {
            let alpha = 0.42 * 0.62 * (1. - f32::from(i) / f32::from(span));
            for point in [left - i - 1, right + i + 1] {
                pixel(buf, point, mid, '─', tone, alpha);
            }
        }
    }
    for i in 0..n {
        let pair = [0, 1].map(|side| {
            column(
                usize::from(i) * 2 + side,
                usize::from(n) * 2,
                phase,
                busy,
                motif,
            )
        });
        let t = (f32::from(i) + 0.5) / f32::from(n);
        let tint = mix(tone, INK, (1. - (t * 2. - 1.).abs()).powi(2) * 0.19);
        for j in 0..3 {
            let mut bits = 0;
            let mut peak = 0f32;
            for (k, mask) in DOTS.iter().enumerate() {
                let a = pair[k / 4][j * 4 + k % 4];
                if a > 0. {
                    bits |= mask;
                    peak = peak.max(a);
                }
            }
            if bits != 0 {
                let alpha = (0.34 + 0.66 * (PI * t).sin()) * (0.62 + 0.26 * peak).min(1.);
                pixel(buf, x + i, mid - 1 + j as u16, braille(bits), tint, alpha);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Crown {
    height: u16,
    dots: Vec<Dot>,
}
struct Dot {
    i: u16,
    j: u16,
    glyph: char,
    row: f32,
    base: f32,
    phase_offset: f32,
    star: bool,
}

impl Crown {
    // Height determines width. Keep one bounded lattice (at most 114 × 44)
    // per view. Tint, placement, motion and the underlying wash stay live.
    fn resample(&mut self, w: u16, h: u16) {
        self.height = h;
        self.dots.clear();
        let width = usize::from(w) * 2;
        let height = usize::from(h) * 4;
        let mut field = vec![0u16; width * height];
        for (i, &value) in CROWN.iter().enumerate() {
            if value == 0 {
                continue;
            }
            let u = ((i % 228) * 2 + 1) * width / 456;
            let v = ((i / 228) * 2 + 1) * height / 352;
            let dot = &mut field[v * width + u];
            *dot = dot.saturating_add(u16::from(value));
        }
        let scale = ((width * height) as f32 / CROWN.len() as f32)
            .sqrt()
            .clamp(0.38, 1.);
        for j in 0..h {
            let v = f32::from(j) / f32::from(h);
            for i in 0..w {
                let mut mask = 0;
                let mut strength = 0.;
                for (k, bit) in DOTS.iter().enumerate() {
                    let offset = (usize::from(j) * 4 + k % 4) * width + usize::from(i) * 2 + k / 4;
                    let sample = field[offset];
                    if sample != 0 {
                        mask |= bit;
                        strength += f32::from(sample);
                    }
                }
                if mask == 0 {
                    continue;
                }
                let n = mask.count_ones();
                let u = f32::from(i) / f32::from(w);
                let base = strength / (n as f32 * 190.) * scale;
                let light = (0.54 + 0.49 * base.min(1.2) - v * 0.22).min(1.);
                let star = n < 4 && (!(0.14..=0.86).contains(&u) || v < 0.32);
                self.dots.push(Dot {
                    i,
                    j,
                    glyph: braille(mask),
                    row: v,
                    base: light,
                    star,
                    phase_offset: if star {
                        f32::from(i) * 0.21 + f32::from(j)
                    } else {
                        u * 6.3 + v * 4.
                    },
                });
            }
        }
    }
    /// Preserve the source's aspect ratio. Each of the 228 × 176 samples
    /// contributes to the corresponding destination dot, even on narrow screens.
    pub(super) fn draw(&mut self, buf: &mut Buffer, area: Rect, phase: f32, tone: Color) {
        let area = area.intersection(buf.area);
        let h = area
            .height
            .min(44)
            .min(area.width.saturating_sub(2).min(114) * 44 / 114);
        if h < 8 {
            return;
        }
        let w = ((h * 114 + 22) / 44).min(area.width - 2);
        let x = area.x + (area.width - w) / 2;
        let y = area.y + (area.height - h) / 2;
        if self.height != h {
            self.resample(w, h);
        }
        let tone = rgb(tone, LAVENDER);
        let bright = mix(tone, INK, 0.44);
        let shade = mix(tone, CHARCOAL, 0.18);
        for dot in &self.dots {
            let tint = mix(bright, shade, dot.row);
            let brightness = if dot.star {
                dot.base * (0.71 + 0.27 * (phase * 1.7 + dot.phase_offset).sin())
            } else {
                dot.base * (0.94 + 0.055 * (phase * 1.1 + dot.phase_offset).sin())
            };
            pixel(buf, x + dot.i, y + dot.j, dot.glyph, tint, brightness);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(mode: usize, phase: f32, tone: Color) -> Buffer {
        let mut b = Buffer::empty(Rect::new(0, 0, 105, 5));
        signal(&mut b, Rect::new(2, 1, 100, 3), phase, false, tone, mode);
        b
    }

    #[test]
    fn motifs_are_distinct_and_reproducible_when_paused() {
        for i in 0..3 {
            let b = frame(i, 0.73, Color::Reset);
            assert_eq!(b, frame(i, 0.73, LAVENDER));
            assert_ne!(b, frame(i, 2.71, LAVENDER));
            assert_ne!(b, frame((i + 1) % 3, 0.73, LAVENDER));
            assert_ne!(b, frame(i, 0.73, super::super::tone(2)));
            assert_eq!(b[(33, 2)].symbol(), "✧");
            assert_eq!(b[(70, 2)].symbol(), "✧");
        }
    }

    #[test]
    fn crown_and_header_clip_to_their_panels() {
        let outer = Rect::new(4, 5, 82, 40);
        let mut b = Buffer::empty(outer);
        let area = Rect::new(7, 10, 63, 27);
        let mut crown = Crown::default();
        crown.draw(&mut b, area, 0., LAVENDER);
        let mut other = Buffer::empty(outer);
        crown.draw(&mut other, area, 0., super::super::tone(8));
        assert_ne!(b, other);
        signal(&mut b, area, 1., true, LAVENDER, 1);
        for y in outer.y..outer.bottom() {
            for x in outer.x..outer.right() {
                if !area.contains((x, y).into()) {
                    assert_eq!(b[(x, y)].symbol(), " ");
                }
            }
        }
        let empty = Rect::new(84, 44, 120, 60);
        let before = b.clone();
        crown.draw(&mut b, empty, 0., LAVENDER);
        signal(&mut b, empty, 1., true, LAVENDER, 0);
        assert_eq!(b, before);
    }

    #[test]
    fn resampling_and_moving_a_cached_crown_matches_cold_paint() {
        let mut crown = Crown::default();
        for area in [
            Rect::new(1, 2, 128, 54),
            Rect::new(3, 1, 130, 54),
            Rect::new(0, 0, 36, 12),
            Rect::new(2, 3, 60, 28),
            Rect::new(0, 1, 36, 12),
        ] {
            let mut b = Buffer::empty(Rect::new(0, 0, 140, 62));
            let mut cold = b.clone();
            crown.draw(&mut b, area, 0.1, LAVENDER);
            Crown::default().draw(&mut cold, area, 0.1, LAVENDER);
            assert_eq!(b, cold);
        }
    }
}
