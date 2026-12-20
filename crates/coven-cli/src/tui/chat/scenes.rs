//! The supplied terminal gallery as inert Braille masks. Each .dots file
//! concatenates the 76, 112 and 156-column exports in row order. One byte
//! per cell is its U+2800 offset (blank = 0). No ANSI or executable content.
use super::ambient::{Background, Surface};
use crate::theme::{self, Appearance, TerminalMode};
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use serde::{Deserialize, Serialize};

macro_rules! gallery {
    ($( $(#[$attr:meta])* $name:ident => $file:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
        #[serde(rename_all = "lowercase")]
        pub(super) enum Scene { $($(#[$attr])* $name),+ }

        impl Scene {
            pub const ALL: &'static [Self] = &[$(Self::$name),+];
            pub fn title(self) -> &'static str {
                match self { $(Self::$name => stringify!($name)),+ }
            }
            fn mask(self) -> &'static [u8] {
                match self { $(Self::$name => include_bytes!(concat!("scenes/", $file, ".dots"))),+ }
            }
        }
    };
}

gallery! {
    // Retired names in chat-settings.json must not reset unrelated preferences.
    #[default]
    #[serde(alias = "throne", alias = "armillary", alias = "stag")]
    Psyche => "psyche", Tiara => "tiara", Grimoire => "grimoire",
    Castle => "castle", Moth => "moth", Familiar => "familiar",
    Circle => "circle", Raven => "raven", Portal => "portal",
}

const REGAL: [(usize, usize); 3] = [(76, 28), (112, 42), (156, 58)];
const ORIGINAL: [(usize, usize); 3] = [(76, 21), (112, 32), (156, 44)];

impl Scene {
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap()
    }
    pub fn step(self, forward: bool) -> Self {
        let len = Self::ALL.len();
        Self::ALL[(self.index() + if forward { 1 } else { len - 1 }) % len]
    }
    fn sizes(self) -> [(usize, usize); 3] {
        match self {
            Self::Psyche | Self::Tiara | Self::Grimoire => REGAL,
            _ => ORIGINAL,
        }
    }

    // Size the destination independently of the source export. In particular
    // crossing 76/112/156 columns must never change the artwork's bounds.
    pub fn bounds(self, area: Rect) -> Rect {
        let (w, h) = self.sizes()[2];
        let (aw, ah) = (usize::from(area.width), usize::from(area.height));
        let (width, height) = if aw * h <= ah * w {
            (area.width, ((aw * h + w / 2) / w) as u16)
        } else {
            (((ah * w + h / 2) / h) as u16, area.height)
        };
        Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        )
    }

    fn source(self, width: u16) -> Mask {
        let sizes = self.sizes();
        let mut data = self.mask();
        let mut best = None;
        let mut distance = usize::MAX;
        for (w, h) in sizes {
            let (pixels, rest) = data.split_at(w * h);
            let delta = w.abs_diff(usize::from(width));
            if delta <= distance {
                best = Some(Mask {
                    width: w,
                    height: h,
                    data: pixels,
                });
                distance = delta;
            }
            data = rest;
        }
        best.unwrap()
    }
}

// Only the last fitted silhouette is retained. Its position, colors, and
// illumination may change without invalidating the dot pattern.
#[derive(Default)]
pub(super) struct Artwork {
    key: Option<(Scene, u16, u16)>,
    dots: Vec<u8>,
}

impl Artwork {
    fn fit(&mut self, scene: Scene, area: Rect) -> Rect {
        let rect = scene.bounds(area);
        let key = (scene, rect.width, rect.height);
        if self.key != Some(key) {
            let mask = scene.source(rect.width);
            self.dots.clear();
            self.dots.reserve(rect.area() as usize);
            for y in 0..rect.height {
                for x in 0..rect.width {
                    self.dots.push(mask.cell(x, y, rect.width, rect.height));
                }
            }
            self.key = Some(key);
        }
        rect
    }

    pub fn draw(
        &mut self,
        background: Background,
        buf: &mut Buffer,
        area: Rect,
        phase: u64,
        mode: TerminalMode,
        appearance: Appearance,
    ) {
        let area = area.intersection(buf.area);
        if area.width < 9 || area.height < 3 {
            return;
        }
        let rect = self.fit(background.scene, area);
        let ink = Surface::Accent.rgb(appearance);
        let pearl = theme::for_appearance(theme::TEXT, appearance);
        let base = Surface::Ground.rgb(appearance);
        let palette: [Color; 24] = std::array::from_fn(|i| {
            let t = i as f32 / 23.0;
            let c = base.lerp(ink, 0.40 + t).lerp(pearl, (t - 0.55) * 1.9);
            theme::ratatui_color_for(background.palette.tint(c), mode, Appearance::Dark)
        });
        let time = (phase % 480) as f32 * std::f32::consts::TAU / 480.0;
        for y in 0..rect.height {
            let v = f32::from(y) / f32::from(rect.height);
            let light = 0.5 + 0.48 * (2.0 * time + v * 1.4).sin();
            for x in 0..rect.width {
                let dots = self.dots[usize::from(y) * usize::from(rect.width) + usize::from(x)];
                if dots == 0 {
                    continue;
                }
                let cell = &mut buf[(rect.x + x, rect.y + y)];
                if mode == TerminalMode::NoColor {
                    cell.set_char(b" .:-=+*#@"[dots.count_ones() as usize] as char);
                    continue;
                }
                let u = f32::from(x) / f32::from(rect.width);
                let sheen = 1.0 / (1.0 + 55.0 * (u - light).powi(2));
                let strength =
                    0.26 + 0.22 * (1.0 - v) + 0.24 * sheen + 0.28 * dots.count_ones() as f32 / 8.0;
                cell.set_char(char::from_u32(0x2800 + u32::from(dots)).unwrap())
                    .set_fg(palette[(strength * 23.0).round() as usize]);
            }
        }
    }
}

struct Mask {
    width: usize,
    height: usize,
    data: &'static [u8],
}

const DOTS: [[u8; 2]; 4] = [[1, 8], [2, 16], [4, 32], [64, 128]];

impl Mask {
    fn lit(&self, x: usize, y: usize) -> bool {
        self.data[(y / 4) * self.width + x / 2] & DOTS[y % 4][x % 2] != 0
    }

    // Integrate the source dots inside each destination dot when shrinking.
    // A fixed ordered threshold retains hairlines without temporal flicker.
    fn sample(&self, x: usize, y: usize, w: usize, h: usize) -> bool {
        if w >= self.width && h >= self.height {
            return self.lit(
                (2 * x + 1) * self.width / (2 * w),
                (2 * y + 1) * self.height / (2 * h),
            );
        }
        let (x0, x1) = (x * self.width, (x + 1) * self.width);
        let (y0, y1) = (y * self.height, (y + 1) * self.height);
        let mut coverage = 0;
        for sy in y0 / h..y1.div_ceil(h) {
            let dy = y1.min((sy + 1) * h) - y0.max(sy * h);
            for sx in x0 / w..x1.div_ceil(w) {
                if self.lit(sx, sy) {
                    coverage += dy * (x1.min((sx + 1) * w) - x0.max(sx * w));
                }
            }
        }
        const THRESHOLD: [[usize; 4]; 4] = [
            [1, 17, 5, 21],
            [25, 9, 29, 13],
            [7, 23, 3, 19],
            [31, 15, 27, 11],
        ];
        coverage * 32 >= self.width * self.height * THRESHOLD[y % 4][x % 4]
    }

    fn cell(&self, x: u16, y: u16, w: u16, h: u16) -> u8 {
        let (x, y, w, h) = (
            usize::from(x),
            usize::from(y),
            usize::from(w),
            usize::from(h),
        );
        if w == self.width && h == self.height {
            return self.data[y * w + x];
        }
        let mut result = 0;
        for (dy, row) in DOTS.iter().enumerate() {
            for (dx, bit) in row.iter().enumerate() {
                if self.sample(2 * x + dx, 4 * y + dy, w, h) {
                    result |= *bit;
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fit_is_centered_and_uses_the_limiting_dimension_at_every_size() {
        for scene in [Scene::Tiara, Scene::Castle] {
            let (sw, sh) = scene.sizes()[2];
            for width in 9..=360 {
                for height in 3..=122 {
                    let area = Rect::new(7, 3, width, height);
                    let rect = scene.bounds(area);
                    assert_eq!(area.intersection(rect), rect);
                    assert!(rect.width == width || rect.height == height);
                    assert!((rect.x - area.x).abs_diff(area.right() - rect.right()) <= 1);
                    assert!((rect.y - area.y).abs_diff(area.bottom() - rect.bottom()) <= 1);
                    let error =
                        (usize::from(rect.width) * sh).abs_diff(usize::from(rect.height) * sw);
                    assert!(error <= sw / 2, "{area:?} -> {rect:?}");
                }
            }
        }
    }

    #[test]
    fn cached_art_matches_a_fresh_paint_after_growing_shrinking_and_switching() {
        let mut cached = Artwork::default();
        for &scene in Scene::ALL {
            for (w, h) in [
                (76, 28),
                (112, 42),
                (260, 104),
                (21, 5),
                (90, 13),
                (13, 72),
                (156, 58),
                (76, 28),
            ] {
                let area = Rect::new(3, 1, w, h);
                let draw = |art: &mut Artwork| {
                    let mut buf = Buffer::empty(Rect::new(0, 0, w + 6, h + 2));
                    art.draw(
                        Background {
                            scene,
                            ..Default::default()
                        },
                        &mut buf,
                        area,
                        71,
                        TerminalMode::TrueColor,
                        Appearance::Dark,
                    );
                    buf
                };
                let actual = draw(&mut cached);
                assert_eq!(actual, draw(&mut Artwork::default()));
                let rect = scene.bounds(area);
                assert!(cached.dots.iter().any(|v| *v != 0));
                for (idx, cell) in actual.content.iter().enumerate() {
                    if cell.symbol() != " " {
                        assert!(rect.contains(actual.pos_of(idx).into()));
                    }
                }
            }
        }
    }

    #[test]
    fn catalog_wraps_and_all_masks_fit_without_controls() {
        assert_eq!(
            Scene::ALL.iter().map(|s| s.title()).collect::<Vec<_>>(),
            [
                "Psyche", "Tiara", "Grimoire", "Castle", "Moth", "Familiar", "Circle", "Raven",
                "Portal"
            ]
        );
        assert_eq!(Scene::default(), Scene::Psyche);
        assert_eq!(Scene::Psyche.step(false), Scene::Portal);
        assert_eq!(Scene::Portal.step(true), Scene::Psyche);
        for &scene in Scene::ALL {
            assert_eq!(scene.step(true).step(false), scene);
            assert_eq!(
                scene.mask().len(),
                scene.sizes().iter().map(|(w, h)| w * h).sum::<usize>()
            );
            for (w, h) in [(25, 7), (76, 28), (112, 42), (156, 58), (210, 72)] {
                let area = Rect::new(2, 3, w, h);
                let mut b = Buffer::empty(area);
                Artwork::default().draw(
                    Background {
                        scene,
                        ..Default::default()
                    },
                    &mut b,
                    area,
                    0,
                    TerminalMode::TrueColor,
                    Appearance::Dark,
                );
                let mut dots = b
                    .content
                    .iter()
                    .filter(|c| c.symbol() != " ")
                    .map(|c| c.symbol().chars().next().unwrap());
                assert!(dots.clone().count() > 8);
                assert!(dots.all(|c| ('\u{2801}'..='\u{28ff}').contains(&c)));
            }
        }
    }
}
