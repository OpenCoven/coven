//! Display-only motion on the welcome and project selection screens.
//! This clock never drives a daemon poll or advances a session.
use super::scenes::{Artwork, Scene};
use crate::theme::{self, Appearance, TerminalMode};
pub(super) use crate::theme::{BackdropPalette as Palette, Surface};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

const FRAME: Duration = Duration::from_millis(125);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Motion {
    Magma,
    Aurora,
    Ripple,
    Silk,
    Stars,
    #[default]
    #[serde(other)]
    Off,
}

impl Motion {
    const ALL: [Self; 6] = [
        Self::Off,
        Self::Magma,
        Self::Aurora,
        Self::Ripple,
        Self::Silk,
        Self::Stars,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Magma => "Magma",
            Self::Aurora => "Aurora",
            Self::Ripple => "Ripple",
            Self::Silk => "Silk",
            Self::Stars => "Stars",
        }
    }

    pub fn step(self, forward: bool) -> Self {
        let i = Self::ALL.iter().position(|m| *m == self).unwrap();
        let n = Self::ALL.len();
        Self::ALL[(i + if forward { 1 } else { n - 1 }) % n]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Background {
    pub scene: Scene,
    pub motion: Motion,
    pub hide_art: bool,
    pub palette: Palette,
}

impl Background {
    pub fn art_height(self, slot: Rect) -> u16 {
        if self.hide_art {
            0
        } else {
            self.scene.bounds(slot).height
        }
    }
}
#[derive(Default)]
pub(super) struct Ambient {
    pub background: Background,
    phase: u64,
    artwork: Artwork,
    next: Option<Instant>,
    visible: bool,
    paused: bool,
}

impl Ambient {
    pub fn begin(&mut self, paused: bool) {
        self.visible = false;
        self.paused = paused;
    }

    // Use only the existing backdrop clock. A still scene never wakes
    // the event loop just to animate the header.
    pub fn wave_phase(&self) -> f32 {
        if self.background.motion == Motion::Off || self.paused {
            0.0
        } else {
            self.phase as f32 * 0.08
        }
    }

    pub fn collection_wave(&mut self, enabled: bool) -> f32 {
        self.visible = enabled && !self.paused && self.background.motion != Motion::Off;
        self.phase as f32 * 0.08
    }

    pub fn wait(&mut self, now: Instant, other: Option<Duration>) -> Option<Duration> {
        if !self.visible || self.paused {
            self.next = None;
            return other;
        }
        let due = self.next.get_or_insert(now + FRAME);
        let remaining = due.saturating_duration_since(now);
        Some(other.map_or(remaining, |d| d.min(remaining)))
    }

    pub fn advance(&mut self, now: Instant) -> bool {
        if self.next.is_some_and(|t| now >= t) {
            self.phase = self.phase.wrapping_add(1);
            self.next = None;
            return true;
        }
        false
    }

    pub fn draw(&mut self, buffer: &mut Buffer, area: Rect, art: Rect, keep: &[Rect], idle: bool) {
        self.render(self.background, buffer, area, art, keep, idle);
    }

    pub fn preview(&mut self, background: Background, buffer: &mut Buffer, area: Rect) {
        self.render(background, buffer, area, area, &[], true);
    }

    fn render(
        &mut self,
        background: Background,
        buffer: &mut Buffer,
        area: Rect,
        art: Rect,
        keep: &[Rect],
        idle: bool,
    ) {
        let mode = theme::mode();
        let appearance = theme::appearance();
        // Off skips the field entirely, including the palette and frame timer.
        // A fixed sheen makes cancelling a preview restore the exact artwork.
        let enabled = background.motion != Motion::Off
            && mode != TerminalMode::NoColor
            && area.width >= 26
            && area.height >= 9
            && !keep.iter().any(|r| r.intersection(area) == area);
        self.visible = enabled && idle;
        if enabled {
            paint(buffer, area, keep, self.phase, mode, appearance, background);
        }
        if background.hide_art {
            return;
        }
        self.artwork.draw(
            background,
            buffer,
            art,
            if enabled { self.phase } else { 0 },
            mode,
            appearance,
        );
    }
}

// Sample a gently warped interference field twice per cell. A narrow crest
// over a broad shoulder gives folds a satin sheen without visible text.
fn fold(x: f32, y: f32, t: f32) -> f32 {
    let u = x + 0.26 * (2.9 * y + t).sin();
    let v = y + 0.29 * (2.6 * x - t).sin();
    let field = 0.56 * (3.1 * u + 1.4 * v + t).sin()
        + 0.38 * (3.5 * v - 1.5 * u - 2.0 * t).sin()
        + 0.18 * (4.7 * u + 3.1 * v + 2.0 * t).cos();
    let crest = field - 0.12;
    let glow = 1.0 / (1.0 + 15.0 * crest * crest);
    let gleam = 1.0 / (1.0 + 330.0 * crest * crest);
    let echo = field + 0.16;
    0.49 * glow + 0.46 * gleam + 0.15 / (1.0 + 145.0 * echo * echo)
}

// Each field repeats over the same two-minute clock as Magma. Coordinates
// use the half-cell grid so that waves and points keep their aspect ratio.
fn aurora(x: f32, y: f32, t: f32) -> f32 {
    let bend = (2.8 * x + t).sin();
    let edge = y + 0.14 - 0.32 * bend - 0.15 * (5.1 * x - 2.0 * t).sin();
    let curtain = (19.0 * x + 2.0 * bend + 1.8 * y - 2.0 * t).sin();
    let veil = if edge < 0.0 { 3.0 } else { 48.0 };
    (0.51 + 0.21 * curtain) / (1.0 + veil * edge * edge) + 0.32 / (1.0 + 230.0 * edge * edge)
}

fn ripple(x: f32, y: f32, t: f32) -> f32 {
    let radius = ((x + 0.45).powi(2) + (y - 0.22).powi(2)).sqrt();
    let wave = 1.0 - (15.0 * radius - 6.0 * t).cos();
    (0.20 + 0.78 / (1.0 + 3.8 * wave)) / (1.0 + 0.20 * radius * radius)
}

fn silk(x: f32, y: f32, t: f32) -> f32 {
    let u = y + 0.49 * x + 0.21 * (2.3 * x + t).sin();
    let wave = 0.5 + 0.5 * (6.0 * u - 2.0 * t).cos();
    0.16 * wave + 0.74 * wave.powi(6)
}

// One seeded glint per tile. Fixed positions prevent noise when repainting
// and a smooth pulse gives each star its own rhythm without any stored pixels.
fn stars(x: f32, y: f32, t: f32) -> f32 {
    let u = (x + 3.0) * 5.0;
    let v = (y + 2.0) * 5.0;
    let mut seed = (u as u32).wrapping_mul(0x9e3779b9) ^ (v as u32).wrapping_mul(0x85ebca6b);
    seed = (seed ^ (seed >> 16)).wrapping_mul(0x7feb352d);
    let dx = u.fract() - 0.16 - 0.68 * (seed & 255) as f32 / 255.0;
    let dy = v.fract() - 0.16 - 0.68 * ((seed >> 8) & 255) as f32 / 255.0;
    let r2 = dx * dx + dy * dy;
    if r2 > 0.10 {
        return 0.0;
    }
    let pulse = (t * (4 + (seed >> 29)) as f32 + (seed >> 16) as f32 * 0.01).cos();
    (0.60 + 0.40 * pulse) / (1.0 + 115.0 * r2)
}

const STEPS: usize = 32;

fn ramp(mode: TerminalMode, appearance: Appearance, palette: Palette) -> [Color; STEPS] {
    let ground = Surface::Ground.rgb(appearance);
    let shade = Surface::Shadow.rgb(appearance);
    let tip = ground.lerp(Surface::Accent.rgb(appearance), 0.19);
    std::array::from_fn(|i| {
        let t = i as f32 / (STEPS - 1) as f32;
        let c = ground.lerp(shade, 2.0 * t).lerp(tip, 2.0 * t - 1.0);
        theme::ratatui_color_for(palette.tint(c), mode, Appearance::Dark)
    })
}

// Fade the field out before it reaches text or a panel. Measure distances
// in half-rows so the fade has approximately the same radius on both axes.
fn clearance(x: u16, y: u16, keep: &[Rect]) -> f32 {
    let mut d2 = 144;
    for r in keep {
        if r.is_empty() {
            continue;
        }
        let dx = x.abs_diff(x.clamp(r.left(), r.right() - 1)).min(12);
        let dy = y.abs_diff(y.clamp(r.top(), r.bottom() - 1)).min(6) * 2;
        d2 = d2.min(dx * dx + dy * dy);
    }
    let a = d2 as f32 / 144.0;
    a * (2.0 - a)
}

fn paint(
    buffer: &mut Buffer,
    area: Rect,
    keep: &[Rect],
    phase: u64,
    mode: TerminalMode,
    appearance: Appearance,
    background: Background,
) {
    let field: fn(f32, f32, f32) -> f32 = match background.motion {
        Motion::Off => return,
        Motion::Magma => fold,
        Motion::Aurora => aurora,
        Motion::Ripple => ripple,
        Motion::Silk => silk,
        Motion::Stars => stars,
    };
    let colors = ramp(mode, appearance, background.palette);
    let t = (phase % 960) as f32 * std::f32::consts::TAU / 960.0;
    let w = f32::from(area.width);
    let h = f32::from(area.height) * 2.0;
    // Keep the composition recognizable in both narrow splits and ultrawide windows.
    let aspect = (w / h).clamp(0.8, 2.1);
    let step = 2.0 / h;
    for py in area.top()..area.bottom() {
        let y = (2.0 * f32::from(py - area.y) + 0.5) * step - 1.0;
        for px in area.left()..area.right() {
            let x = ((f32::from(px - area.x) + 0.5) * 2.0 / w - 1.0) * aspect;
            let fade = clearance(px, py, keep);
            let sample = |v| {
                let value = (field(x, v, t) * fade).min(1.0);
                colors[(value * (STEPS - 1) as f32).round() as usize]
            };
            let cell = &mut buffer[(px, py)];
            if fade == 0.0 {
                cell.set_bg(colors[0]);
                continue;
            }
            let upper = sample(y);
            let lower = sample(y + step);
            cell.set_bg(lower);
            if upper != lower {
                cell.set_char('▀').set_fg(upper);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scene_is_repeatable_responsive_and_leaves_the_foreground_clear() {
        for (w, h) in [(32, 12), (86, 45), (185, 62), (240, 80)] {
            let area = Rect::new(0, 0, w, h);
            let card = Rect::new(w / 4, h / 3, w / 2, h / 3);
            for mode in [TerminalMode::TrueColor, TerminalMode::Indexed256] {
                for appearance in [Appearance::Dark, Appearance::Light] {
                    for &motion in &Motion::ALL[1..] {
                        let draw = |phase| {
                            let mut b = Buffer::empty(area);
                            paint(
                                &mut b,
                                area,
                                &[card],
                                phase,
                                mode,
                                appearance,
                                Background {
                                    motion,
                                    ..Default::default()
                                },
                            );
                            b
                        };
                        let a = draw(0);
                        assert_eq!(a, draw(0));
                        assert!(a != draw(28), "{motion:?} {mode:?} {appearance:?} {w}x{h}");
                        assert_eq!(a, draw(960));
                        assert!(a.content.iter().all(|c| matches!(c.symbol(), " " | "▀")));
                        assert!(
                            a.content
                                .iter()
                                .any(|c| c.bg != a[(w / 2, h / 2)].bg || c.symbol() == "▀"),
                            "{motion:?} {mode:?} {appearance:?} {w}x{h}"
                        );
                        assert!(a.content.iter().all(|c| c.bg != Color::Reset));
                        let ground = ramp(mode, appearance, Palette::Duo)[0];
                        for y in card.top()..card.bottom() {
                            for x in card.left()..card.right() {
                                assert_eq!(a[(x, y)].symbol(), " ");
                                assert_eq!(a[(x, y)].bg, ground);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn off_skips_field_and_timer_and_restores_the_same_scene_after_preview() {
        let mut ambient = Ambient::default();
        let area = Rect::new(0, 0, 92, 34);
        let now = Instant::now();
        let mut before = Buffer::empty(area);
        ambient.draw(&mut before, area, area, &[], true);
        assert_eq!(ambient.wait(now, None), None);
        assert!(before.content.iter().all(|c| c.symbol() != "▀"));
        let mut preview = ambient.background;
        for expected in Motion::ALL[1..].iter().copied() {
            let prior = preview.motion;
            preview.motion = prior.step(true);
            assert_eq!(preview.motion, expected);
            assert_eq!(expected.step(false), prior);
            ambient.preview(preview, &mut Buffer::empty(area), area);
            if theme::mode() != TerminalMode::NoColor {
                assert_eq!(ambient.wait(now, None), Some(FRAME));
                assert!(ambient.advance(now + FRAME));
            }
        }
        assert_eq!(preview.motion.step(true), Motion::Off);
        assert_eq!(ambient.background.motion, Motion::Off);
        let mut after = Buffer::empty(area);
        ambient.draw(&mut after, area, area, &[], true);
        assert_eq!(ambient.wait(now, None), None);
        assert_eq!(before, after);
    }

    #[test]
    fn plain_background_and_monochrome_are_independent_of_motion() {
        let mut a = Ambient::default();
        let area = Rect::new(0, 0, 80, 28);
        a.background.hide_art = true;
        assert_eq!(a.background.art_height(area), 0);
        let mut blank = Buffer::empty(area);
        a.draw(&mut blank, area, area, &[], true);
        assert_eq!(blank, Buffer::empty(area));
        a.background.motion = Motion::Magma;
        a.draw(&mut blank, area, area, &[], true);
        assert!(blank
            .content
            .iter()
            .all(|c| matches!(c.symbol(), " " | "▀")));
        for c in ramp(TerminalMode::TrueColor, Appearance::Dark, Palette::Mono) {
            assert!(theme::is_grayscale(c));
        }
        assert_eq!(Palette::Mono.toggle(), Palette::Duo);
    }

    #[test]
    fn static_review_and_catalog_do_not_request_idle_frames() {
        let mut ambient = Ambient::default();
        ambient.collection_wave(true);
        assert!(ambient.wait(Instant::now(), None).is_none());
        ambient.background.motion = Motion::Silk;
        ambient.collection_wave(true);
        assert!(ambient.wait(Instant::now(), None).is_some());
        ambient.collection_wave(false);
        assert!(ambient.wait(Instant::now(), None).is_none());
    }

    #[test]
    fn motion_wait_never_delays_input_or_session_work_or_replays_missed_frames() {
        let mut a = Ambient::default();
        let t = Instant::now();
        assert_eq!(a.wait(t, None), None);
        a.visible = true;
        assert_eq!(a.wait(t, Some(Duration::ZERO)), Some(Duration::ZERO));
        assert_eq!(a.wait(t, None), Some(FRAME));
        assert!(!a.advance(t));
        assert!(a.advance(t + FRAME * 10));
        assert_eq!(a.phase, 1);
        assert_eq!(a.wait(t + FRAME * 10, None), Some(FRAME));
        a.begin(true);
        a.visible = true;
        assert_eq!(a.wait(t, None), None);
        assert!(!a.advance(t + FRAME * 20));
    }
}
