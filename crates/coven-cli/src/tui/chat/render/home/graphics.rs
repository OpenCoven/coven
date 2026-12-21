//! Optional native image layer. Only bundled artwork and fixed theme borders become
//! terminal graphics. Keep both user files and transcript text out of control sequences.
use super::assets;
use crate::tui::chat::browser::GraphicsProtocol as Protocol;
use base64::{engine::general_purpose::STANDARD, Engine};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    style::Color,
};
use std::io::{self, Write};

macro_rules! tiles {
    ($($name:literal),*) => {[$(include_bytes!(concat!("assets/kitty/", $name, ".png")) as &[u8]),*]};
}
pub(super) static TILES: [&[u8]; 15] = tiles!(
    "builder",
    "weaver",
    "examiner",
    "muse",
    "sentinel",
    "strategist",
    "herald",
    "supreme",
    "keeper",
    "claude",
    "codex",
    "clip",
    "mic",
    "copilot",
    "agy"
);

// The bundle is ordered exactly like theme::home::FACES. No paths or
// pixel data come from the active session or a remote harness.
#[derive(Clone, Copy)]
pub(super) enum Control {
    Attach,
    Attached,
    Claude,
    Codex,
    ClaudeOpen,
    CodexOpen,
    Voice,
    Listening,
    Send,
    Stop,
    Avatar,
}
impl Control {
    fn role(self) -> &'static str {
        match self {
            Self::Attach => "attach",
            Self::Attached => "attach-marked",
            Self::Claude => "engine-claude",
            Self::ClaudeOpen => "engine-claude-open",
            Self::Codex => "engine-codex",
            Self::CodexOpen => "engine-codex-open",
            Self::Voice => "voice",
            Self::Listening => "listening",
            Self::Send => "send",
            Self::Stop => "stop",
            Self::Avatar => "avatar",
        }
    }
}
use super::atlas::{image, tile, COUNT};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Placement {
    id: usize,
    area: Rect,
    background: Color,
    z: i32,
    crop: Option<Rect>,
}

// A two-column tile is approximately square. Match the toggle's radius
// while meeting the box-drawing strokes at the center of each edge cell.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Segment {
    Arc,
    Horizontal,
    Vertical,
}
#[derive(Clone, Copy, PartialEq, Eq)]
struct BorderTile {
    segment: Segment,
    right: bool,
    bottom: bool,
    matte: Color,
    fill: Color,
    edge: Color,
}
impl BorderTile {
    fn png(self) -> Option<Vec<u8>> {
        use crate::theme::home::mix;
        use image::{codecs::png::PngEncoder, ImageEncoder};
        let mut pixels = [0u8; 32 * 32 * 3];
        for y in 0..32 {
            for x in 0..32 {
                let (cx, cy) = (23.5, 31.5);
                let dx = (cx - x as f32).max(0.);
                let dy = (cy - y as f32).max(0.);
                let d = match self.segment {
                    Segment::Arc => dx.hypot(dy) - 16.,
                    Segment::Horizontal => cy - 16.0 - y as f32,
                    Segment::Vertical => (15.5 - x as f32) / 2.,
                };
                let coverage = |v: f32| (100. * v.clamp(0., 1.)) as u16;
                let bg = mix(self.matte, self.fill, coverage(0.5 - d));
                let pixel = crate::theme::home::pixel_channels(mix(
                    bg,
                    self.edge,
                    coverage(1.5 - d.abs()),
                ))?;
                let row = if self.bottom { 31 - y } else { y };
                let col = if self.right { 31 - x } else { x };
                let idx = (row * 32 + col) * 3;
                pixels[idx..idx + 3].copy_from_slice(&pixel);
            }
        }
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&pixels, 32, 32, image::ExtendedColorType::Rgb8)
            .ok()?;
        Some(bytes)
    }
}

#[derive(Default)]
pub(in crate::tui::chat) struct Graphics {
    protocol: Protocol,
    captures_image_clicks: bool,
    force: bool,
    borders: Vec<(BorderTile, Vec<u8>)>,
    // Only the current bundled hover asset is decoded, never user data.
    hover_source: Option<(usize, image::RgbaImage)>,
    fragments: std::collections::HashMap<(usize, Rect), Vec<u8>>,
    frames: Vec<(Rect, Color)>,
    base: u32,
    loaded: std::collections::BTreeSet<usize>,
    front: Vec<Placement>,
    next: Vec<Placement>,
}

impl Graphics {
    pub(in crate::tui::chat) fn frame(&mut self, r: Rect, matte: Color) {
        if self.base != 0 && r.width >= 4 && r.height >= 3 {
            self.frames.push((r, matte));
        }
    }
    // Only replace untouched border cells. No text, selections, or images
    // from an overlapping menu may be covered by a corner.
    fn round_frame(&mut self, buf: &Buffer, r: Rect, matte: Color) {
        if r.intersection(buf.area) != r {
            return;
        }
        let inner = r.inner(ratatui::layout::Margin::new(1, 1));
        let fill = buf[(inner.x + inner.width / 2, inner.y)].bg;
        for (right, bottom) in [(false, false), (true, false), (false, true), (true, true)] {
            let x = if right { r.right() - 2 } else { r.x };
            let y = if bottom { r.bottom() - 1 } else { r.y };
            let tip = &buf[(x + u16::from(right), y)];
            let glyph = match (right, bottom) {
                (false, false) => "╭",
                (true, false) => "╮",
                (false, true) => "╰",
                (true, true) => "╯",
            };
            if tip.symbol() != glyph
                || [matte, fill, tip.fg]
                    .into_iter()
                    .any(|c| crate::theme::home::pixel_channels(c).is_none())
            {
                continue;
            }
            let tile = BorderTile {
                segment: Segment::Arc,
                right,
                bottom,
                matte,
                fill,
                edge: tip.fg,
            };
            let line = &buf[(x + u16::from(!right), y)];
            if line.symbol() == "─" && line.fg == tip.fg {
                self.place_border(Rect::new(x, y, 2, 1), tile);
            }
            let (area, symbol, segment) = if right == bottom {
                (
                    Rect::new(r.x + 2, y, r.width - 4, 1),
                    "─",
                    Segment::Horizontal,
                )
            } else {
                (
                    Rect::new(
                        if right { r.right() - 1 } else { r.x },
                        inner.y,
                        1,
                        inner.height,
                    ),
                    "│",
                    Segment::Vertical,
                )
            };
            if !area.is_empty()
                && area
                    .positions()
                    .all(|pos| buf[pos].symbol() == symbol && buf[pos].fg == tip.fg)
            {
                self.place_border(area, BorderTile { segment, ..tile });
            }
        }
    }
    fn place_border(&mut self, area: Rect, key: BorderTile) {
        if self.next.iter().any(|p| p.area.intersects(area)) {
            return;
        }
        let index = if let Some(i) = self.borders.iter().position(|(k, _)| *k == key) {
            i
        } else {
            let Some(bytes) = key.png() else {
                return;
            };
            // Recycle only tiles absent from both frames. Kitty replaces
            // the image on upload, so a live placement must keep its ID.
            if self.borders.len() < 128 {
                self.borders.push((key, bytes));
                self.borders.len() - 1
            } else {
                let Some(slot) = (0..self.borders.len()).find(|slot| {
                    !self
                        .front
                        .iter()
                        .chain(&self.next)
                        .any(|p| p.id == COUNT + slot)
                }) else {
                    return;
                };
                self.loaded.remove(&(COUNT + slot));
                self.borders[slot] = (key, bytes);
                slot
            }
        };
        self.next.push(Placement {
            id: COUNT + index,
            area,
            background: key.matte,
            z: 1,
            crop: None,
        });
    }
    pub(super) fn detect(&mut self) {
        self.protocol = Protocol::detect();
        // Warp-based panes forward motion over OSC 1337 images but intercept
        // presses. Replace only the tile under the pointer with terminal cells.
        self.captures_image_clicks = self.inline()
            && matches!(
                std::env::var("TERM_PROGRAM")
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .as_str(),
                "warpterminal" | "warp" | "castcodes" | "cast-codes"
            );
        if matches!(self.protocol, Protocol::Kitty | Protocol::Iterm) {
            // Reserve an unpredictable ID range for this invocation alone.
            self.base = (uuid::Uuid::new_v4().as_u128() as u32 & 0x7fff_f800) + 1;
        }
    }
    pub(in crate::tui::chat) fn begin(&mut self) {
        self.next.clear();
        if self.fragments.len() > 64 {
            self.fragments.clear();
        }
        self.frames.clear();
    }
    // Reserve only visible placements after overlays have been laid out.
    // Ratatui repaints skipped cells when the image moves or disappears.
    pub(in crate::tui::chat) fn reserve(&mut self, buf: &mut Buffer, resized: bool) {
        self.force = resized;
        self.next
            .retain(|p| p.area.intersection(buf.area) == p.area);
        for i in 0..self.frames.len() {
            let (area, matte) = self.frames[i];
            self.round_frame(buf, area, matte);
        }
        // Kitty draws separate layers. Only inline iTerm images own cells.
        if self.protocol != Protocol::Iterm {
            return;
        }
        for placement in &mut self.next {
            let r = placement.area;
            placement.background = buf[(r.x, r.y)].bg;
            for pos in r.positions() {
                buf[pos].set_diff_option(CellDiffOption::Skip);
            }
        }
    }
    pub(super) fn cover(&mut self, r: Rect) {
        self.frames.retain(|(area, ..)| !r.intersects(*area));
        self.next.retain(|p| !r.intersects(p.area))
    }
    pub(super) fn captures_image_clicks(&self) -> bool {
        self.captures_image_clicks
    }
    pub(super) fn inline(&self) -> bool {
        self.protocol == Protocol::Iterm
    }
    pub(super) fn layered(&self) -> bool {
        self.base != 0 && self.protocol == Protocol::Kitty
    }
    fn layer(&mut self, id: usize, area: Rect, z: i32) -> bool {
        if self.base == 0 || id >= COUNT || area.is_empty() || (z < 0 && !self.layered()) {
            return false;
        }
        self.next.push(Placement {
            id,
            area,
            z,
            crop: None,
            background: Color::Reset,
        });
        true
    }
    pub(super) fn skin(&mut self, order: usize, kind: &str, state: &str, r: Rect) -> bool {
        let z = if kind == "menu" && state != "surface" {
            -1
        } else {
            -2
        };
        let id = tile(order, kind, state, false);
        // Stretch only the center of tall project cards and multiline drafts.
        // Keep the dotted upper corner and the bottom radius at their native scale.
        let (sx, sy, left, right) = match kind {
            "composer" if r.width >= 5 && r.height >= 3 => {
                ([0, 34, 1310, 1344], [0, 34, 68, 102], 2, 2)
            }
            "rail" if r.width >= 21 && r.height > 3 => {
                ([0, 32, 304, 456], [0, 52, 104, 156], 2, 10)
            }
            _ => return self.layer(id, r, z),
        };
        if !self.layered() || id >= COUNT {
            return false;
        }
        let xs = [r.x, r.x + left, r.right() - right, r.right()];
        let ys = [r.y, r.y + 1, r.bottom() - 1, r.bottom()];
        for j in 0..3 {
            for i in 0..3 {
                let dst = Rect::new(xs[i], ys[j], xs[i + 1] - xs[i], ys[j + 1] - ys[j]);
                let src = Rect::new(sx[i], sy[j], sx[i + 1] - sx[i], sy[j + 1] - sy[j]);
                self.next.push(Placement {
                    id,
                    area: dst,
                    z,
                    crop: Some(src),
                    background: Color::Reset,
                });
            }
        }
        true
    }
    pub(super) fn push(&mut self, i: usize, r: Rect) -> bool {
        if self.base == 0 || i >= COUNT || r.height == 0 || r.width < 2 {
            return false;
        }
        let h = r.height.min(r.width / 2);
        let w = 2 * h;
        self.layer(
            i,
            Rect::new(r.x + (r.width - w) / 2, r.y + (r.height - h) / 2, w, h),
            1,
        )
    }
    // Warp intercepts clicks on inline PNGs. Keep the supplied portrait
    // everywhere except the single terminal cell directly beneath the mouse.
    // Approximate that cell with two samples from the same image so the
    // button remains visible and receives an ordinary terminal click.
    pub(super) fn clickable_portrait(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        id: usize,
        (x, y): (u16, u16),
    ) -> bool {
        use crate::theme::home::{mix, pixel};
        use image::{codecs::png::PngEncoder, GenericImageView, ImageEncoder};
        if !self.captures_image_clicks || id >= COUNT || !r.contains((x, y).into()) {
            return false;
        }
        if self
            .hover_source
            .as_ref()
            .is_none_or(|(last, _)| *last != id)
        {
            let Ok(png) = image::load_from_memory(image(id)) else {
                return false;
            };
            self.hover_source = Some((id, png.into_rgba8()));
        }
        let Some((_, source)) = &self.hover_source else {
            return false;
        };
        let sx = |col: u16| u32::from(col - r.x) * source.width() / u32::from(r.width);
        let sy = |row: u16| u32::from(row - r.y) * source.height() / u32::from(r.height);
        let parts = [
            Rect::new(r.x, r.y, r.width, y - r.y),
            Rect::new(r.x, y, x - r.x, 1),
            Rect::new(x + 1, y, r.right() - x - 1, 1),
            Rect::new(r.x, y + 1, r.width, r.bottom() - y - 1),
        ];
        let start = self.next.len();
        for area in parts.into_iter().filter(|a| !a.is_empty()) {
            let crop = Rect::new(
                sx(area.x) as u16,
                sy(area.y) as u16,
                (sx(area.right()) - sx(area.x)) as u16,
                (sy(area.bottom()) - sy(area.y)) as u16,
            );
            if let std::collections::hash_map::Entry::Vacant(entry) =
                self.fragments.entry((id, crop))
            {
                let view = source
                    .view(
                        crop.x.into(),
                        crop.y.into(),
                        crop.width.into(),
                        crop.height.into(),
                    )
                    .to_image();
                let mut bytes = Vec::new();
                if PngEncoder::new_with_quality(
                    &mut bytes,
                    image::codecs::png::CompressionType::Fast,
                    image::codecs::png::FilterType::NoFilter,
                )
                .write_image(
                    &view,
                    view.width(),
                    view.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .is_err()
                {
                    self.next.truncate(start);
                    return false;
                }
                entry.insert(bytes);
            }
            self.next.push(Placement {
                id,
                area,
                background: Color::Reset,
                z: 1,
                crop: Some(crop),
            });
        }
        let cell = &mut buf[(x, y)];
        let sample = |v| {
            let [r, g, b, a] = source.get_pixel(u32::midpoint(sx(x), sx(x + 1)), v).0;
            mix(cell.bg, pixel(r, g, b), u16::from(a) * 100 / 255)
        };
        let top = sy(y);
        let step = sy(y + 1) - top;
        let (upper, lower) = (sample(top + step / 4), sample(top + step * 3 / 4));
        cell.set_char('▀').set_fg(upper).set_bg(lower);
        true
    }
    pub(super) fn button(&mut self, r: Rect, order: usize, control: Control, state: &str) -> bool {
        let compact = r.width == 4 && r.height == 3;
        let id = tile(order, control.role(), state, compact);
        if self.layered() || compact {
            self.layer(id, r, 1)
        } else {
            self.push(id, r)
        }
    }
    pub(super) fn portrait(
        &mut self,
        buf: &mut Buffer,
        r: Rect,
        order: usize,
        state: &str,
        phase: Option<f32>,
    ) {
        const PULSE: [&str; 9] = [
            "busy-0", "busy-1", "busy-2", "busy-3", "busy-4", "busy-5", "busy-6", "busy-7",
            "busy-8",
        ];
        let state = if let Some(phase) = phase {
            let frame = (phase / (3.0 * 0.1375)) as usize % 16;
            PULSE[frame.min(16 - frame)]
        } else {
            state
        };
        if !self.button(r, order, Control::Avatar, state) {
            assets::avatar(buf, r, order);
        }
    }
    pub(super) fn avatar(&mut self, buf: &mut Buffer, r: Rect, i: usize) {
        if i >= 9 || !self.push(i, r) {
            assets::avatar(buf, r, i)
        }
    }
    pub(super) fn harness(&mut self, buf: &mut Buffer, r: Rect, logo: assets::Logo) {
        if !self.push(logo.tile(), r) {
            logo.draw(buf, r)
        }
    }
    pub(in crate::tui::chat) fn sync(&mut self, mut out: impl Write) -> io::Result<()> {
        let force = std::mem::take(&mut self.force);
        if self.next == self.front && (!force || self.next.is_empty()) {
            return Ok(());
        }
        let mut updates = Vec::new();
        updates.extend_from_slice(b"\x1b7");
        for (idx, old) in self.front.iter().enumerate() {
            if self.protocol == Protocol::Kitty
                && (force || self.front.get(idx) != self.next.get(idx))
            {
                write!(
                    updates,
                    "\x1b_Ga=d,d=i,i={},p={},q=2\x1b\\",
                    self.base + old.id as u32,
                    idx + 1
                )?;
            }
        }
        for (
            idx,
            &Placement {
                id: i,
                area: r,
                background: bg,
                z,
                crop,
            },
        ) in self.next.iter().enumerate()
        {
            let fragment = if self.inline() {
                crop.and_then(|rect| self.fragments.get(&(i, rect)))
            } else {
                None
            };
            if !force && self.front.get(idx) == self.next.get(idx) {
                continue;
            }
            let bytes = if let Some(bytes) = fragment {
                bytes.as_slice()
            } else if i < COUNT {
                image(i)
            } else {
                self.borders[i - COUNT].1.as_slice()
            };
            // Clear the former tile under transparent parts of the next one.
            if self.protocol == Protocol::Iterm {
                crate::theme::write_cell_background(&mut updates, bg)?;
                for y in r.top()..r.bottom() {
                    write!(updates, "\x1b[{};{}H", y + 1, r.x + 1)?;
                    updates.extend(std::iter::repeat_n(b' ', usize::from(r.width)));
                }
                write!(updates, "\x1b[{};{}H\x1b]1337;File=inline=1;size={};width={};height={};preserveAspectRatio={};doNotMoveCursor=1:{}\x07",
                    r.y+1, r.x+1, bytes.len(), r.width, r.height, u8::from(i<COUNT && fragment.is_none()), STANDARD.encode(bytes))?;
                continue;
            }
            let id = self.base + i as u32;
            if !self.loaded.contains(&i) {
                let encoded = STANDARD.encode(bytes);
                let mut chunks = encoded.as_bytes().chunks(4096).peekable();
                let mut first = true;
                while let Some(chunk) = chunks.next() {
                    updates.extend_from_slice(b"\x1b_G");
                    if first {
                        write!(updates, "a=t,f=100,i={id},")?;
                        first = false
                    }
                    write!(updates, "q=2,m={};", u8::from(chunks.peek().is_some()))?;
                    updates.extend_from_slice(chunk);
                    updates.extend_from_slice(b"\x1b\\");
                }
                self.loaded.insert(i);
            }
            let source = crop
                .map(|s| format!(",x={},y={},w={},h={}", s.x, s.y, s.width, s.height))
                .unwrap_or_default();
            write!(
                updates,
                "\x1b[{};{}H\x1b_Ga=p,i={id},p={},q=2,C=1,z={z}{source},c={},r={}\x1b\\",
                r.y + 1,
                r.x + 1,
                idx + 1,
                r.width,
                r.height
            )?;
        }
        updates.extend_from_slice(b"\x1b8");
        out.write_all(&updates)?;
        out.flush()?;
        self.front.clone_from(&self.next);
        Ok(())
    }
    pub(in crate::tui::chat) fn finish(&mut self, mut out: impl Write) -> io::Result<()> {
        for &i in &self.loaded {
            write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.base + i as u32)?;
        }
        out.flush()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picker_and_composer_use_the_supplied_logos_at_both_scales() {
        let mut graphics = Graphics {
            protocol: Protocol::Kitty,
            base: 1,
            ..Default::default()
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 8, 4));
        for (name, png) in [
            (
                "claude",
                include_bytes!("assets/kitty/claude.png").as_slice(),
            ),
            ("codex", include_bytes!("assets/kitty/codex.png").as_slice()),
            (
                "copilot",
                include_bytes!("assets/kitty/copilot.png").as_slice(),
            ),
            ("agy", include_bytes!("assets/kitty/agy.png").as_slice()),
        ] {
            for h in [1, 2, 3] {
                graphics.begin();
                let area = Rect::new(1, 1, 6, h);
                graphics.harness(&mut buf, area, assets::Logo::for_harness(name));
                let &[Placement {
                    id,
                    area: placement,
                    ..
                }] = graphics.next.as_slice()
                else {
                    panic!("missing {name}");
                };
                assert_eq!(TILES[id], png);
                assert_eq!(placement.intersection(area), placement);
                assert_eq!(placement.width, 2 * h);
            }
        }
        graphics.begin();
        graphics.harness(
            &mut buf,
            Rect::new(0, 0, 4, 1),
            assets::Logo::for_harness("unknown"),
        );
        assert!(graphics.next.is_empty());
    }

    #[test]
    fn every_order_keeps_its_own_controls_and_ping_pong_frames() {
        let mut g = Graphics {
            protocol: Protocol::Kitty,
            base: 100,
            ..Default::default()
        };
        let area = Rect::new(0, 0, 6, 3);
        let mut buf = Buffer::empty(area);
        for (i, (_, order, _)) in super::super::FACES.iter().enumerate() {
            let folder = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("src/tui/chat/render")
                .join("home")
                .join("assets/kitty")
                .join(order.to_ascii_lowercase());
            for (control, name) in [
                (Control::Attach, "attach"),
                (Control::Attached, "attach-marked"),
                (Control::Claude, "engine-claude"),
                (Control::ClaudeOpen, "engine-claude-open"),
                (Control::Codex, "engine-codex"),
                (Control::CodexOpen, "engine-codex-open"),
                (Control::Send, "send"),
                (Control::Stop, "stop"),
                (Control::Listening, "listening"),
                (Control::Voice, "voice"),
                (Control::Avatar, "avatar"),
            ] {
                for state in ["idle", "hover", "pressed", "focus"] {
                    let file = folder.join(name).join(format!("{state}.png"));
                    assert_eq!(
                        image(tile(i, control.role(), state, false)),
                        std::fs::read(file).unwrap()
                    );
                }
            }
            for (frame, n) in [0, 1, 2, 3, 4, 5, 6, 7, 8, 7, 6, 5, 4, 3, 2, 1]
                .iter()
                .enumerate()
            {
                g.begin();
                g.portrait(
                    &mut buf,
                    area,
                    i,
                    "idle",
                    Some((frame as f32 + 0.5) * 3.0 * 0.1375),
                );
                assert_eq!(
                    image(g.next[0].id),
                    std::fs::read(folder.join(format!("avatar/busy-{n}.png"))).unwrap()
                );
            }
        }
        assert!(!g.button(area, usize::MAX, Control::Stop, "idle"));
    }
    #[test]
    fn only_bundled_tiles_are_uploaded_and_unchanged_frames_are_silent() {
        let mut g = Graphics {
            protocol: Protocol::Kitty,
            base: 100,
            ..Default::default()
        };
        let r = Rect::new(3, 4, 6, 3);
        assert!(!g.push(COUNT, r));
        let mut bytes = Vec::new();
        for i in 0..COUNT {
            let tile = image(i);
            assert!(tile.starts_with(b"\x89PNG\r\n\x1a\n"));
            g.begin();
            assert!(g.push(i, r));
            bytes.clear();
            g.sync(&mut bytes).unwrap();
            let s = std::str::from_utf8(&bytes).unwrap();
            assert!(s.contains("a=p,"));
            let mut data = String::new();
            for part in s.split("\x1b_G").filter(|p| p.contains("m=")) {
                let body = part
                    .split_once(';')
                    .unwrap()
                    .1
                    .split_once("\x1b\\")
                    .unwrap()
                    .0;
                assert!(body.len() <= 4096);
                data.push_str(body)
            }
            assert_eq!(STANDARD.decode(data).unwrap(), tile);
            bytes.clear();
            g.sync(&mut bytes).unwrap();
            assert!(bytes.is_empty());
        }
        g.cover(r);
        g.sync(&mut bytes).unwrap();
        g.finish(&mut bytes).unwrap();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.contains(&format!("d=i,i={},p=1", 99 + COUNT)));
        assert_eq!(s.matches("d=I,i=").count(), COUNT);
    }

    #[test]
    fn inline_hover_leaves_only_the_pointer_cell_clear_and_keeps_original_pixels() {
        use crate::theme::home::BG;
        let mut g = Graphics {
            protocol: Protocol::Iterm,
            captures_image_clicks: true,
            base: 1,
            ..Default::default()
        };
        for (w, h) in [(6, 3), (4, 3), (8, 4), (4, 2), (2, 1)] {
            let r = Rect::new(2, 2, w, h);
            let id = tile(0, "avatar", "hover", w == 4 && h == 3);
            let source = image::load_from_memory(image(id)).unwrap().into_rgba8();
            for pos in r.positions() {
                g.begin();
                let mut buf = Buffer::empty(r);
                super::super::fill(&mut buf, r, BG);
                assert!(g.clickable_portrait(&mut buf, r, id, (pos.x, pos.y)));
                g.reserve(&mut buf, false);
                assert_eq!(buf[pos].symbol(), "▀");
                for cell in r.positions() {
                    assert_eq!(
                        g.next.iter().filter(|p| p.area.contains(cell)).count(),
                        usize::from(cell != pos)
                    );
                }
                for p in &g.next {
                    let crop = p.crop.unwrap();
                    let png = &g.fragments[&(id, crop)];
                    let actual = image::load_from_memory(png).unwrap().into_rgba8();
                    assert_eq!(
                        actual,
                        image::imageops::crop_imm(
                            &source,
                            crop.x.into(),
                            crop.y.into(),
                            crop.width.into(),
                            crop.height.into()
                        )
                        .to_image()
                    );
                }
            }
        }
    }
    #[test]
    fn border_tiles_leave_text_intact_and_are_reused() {
        use crate::theme::home::{BG, LAV, SURFACE};
        let r = Rect::new(2, 1, 24, 4);
        for protocol in [Protocol::Iterm, Protocol::Kitty] {
            let mut g = Graphics {
                protocol,
                base: 1,
                ..Default::default()
            };
            let mut buf = Buffer::empty(r);
            super::super::card(&mut buf, r, SURFACE, LAV);
            for _ in 0..2 {
                g.begin();
                g.frame(r, BG);
                g.reserve(&mut buf, false);
                assert_eq!(g.next.len(), 8);
                assert_eq!(g.borders.len(), 8);
                assert_eq!(g.next.iter().map(|p| p.area.area()).sum::<u32>(), 52);
                assert!(g.next.iter().all(|p| !p.area.contains((4, 2).into())));
            }
            g.begin();
            buf[(5, 1)].set_symbol("A");
            g.frame(r, BG);
            g.reserve(&mut buf, false);
            assert!(!g.next.iter().any(|p| p.area.contains((5, 1).into())));
        }
    }
    #[test]
    fn iterm_uses_original_png_and_redraws_only_after_resize_or_change() {
        let mut g = Graphics {
            protocol: Protocol::Iterm,
            base: 1,
            ..Default::default()
        };
        let r = Rect::new(1, 1, 6, 3);
        let mut bytes = Vec::new();
        let mut buf = Buffer::empty(r);
        assert!(g.push(0, r));
        for (resize, emits) in [(false, true), (false, false), (true, true)] {
            g.reserve(&mut buf, resize);
            bytes.clear();
            g.sync(&mut bytes).unwrap();
            assert_eq!(!bytes.is_empty(), emits);
            if emits {
                let stream = std::str::from_utf8(&bytes).unwrap();
                assert!(stream.contains("\x1b[2;2H\x1b]1337;File=inline=1;"));
                assert!(stream.contains("width=6;height=3;"));
                assert!(stream.contains(&STANDARD.encode(TILES[0])));
                assert!(stream.ends_with("\x07\x1b8"));
            }
        }
        g.cover(r);
        assert!(g.next.is_empty());
        let empty = Buffer::empty(r);
        assert_eq!(buf.diff(&empty).len(), 18);
    }
}
#[cfg(test)]
mod fit_tests {
    use super::*;
    #[test]
    fn all_rims_partition_the_box_without_gaps_or_overdraw() {
        for order in 0..9 {
            for state in ["idle", "hover", "typing", "drop"] {
                let id = tile(order, "composer", state, false);
                assert_eq!(&image(id)[16..24], &[0, 0, 5, 64, 0, 0, 0, 102]);
                for width in [30, 31, 45, 49, 50, 51, 72, 94, 112] {
                    for height in 3..=10 {
                        let mut g = Graphics {
                            base: 1,
                            protocol: Protocol::Kitty,
                            ..Default::default()
                        };
                        let rect = Rect::new(4, 7, width, height);
                        assert!(g.skin(order, "composer", state, rect));
                        assert_eq!(g.next.len(), 9);
                        let mut area = 0;
                        for (
                            k,
                            &Placement {
                                id: i,
                                area: d,
                                z,
                                crop: src,
                                ..
                            },
                        ) in g.next.iter().enumerate()
                        {
                            assert_eq!((i, z), (id, -2));
                            assert_eq!(d.intersection(rect), d);
                            assert!(g.next[..k].iter().all(|prev| !prev.area.intersects(d)));
                            let s = src.unwrap();
                            assert!(s.right() <= 1344 && s.bottom() <= 102);
                            area += d.area();
                        }
                        assert_eq!(area, rect.area());
                        g.cover(rect);
                        assert!(g.next.is_empty());
                    }
                }
            }
        }
    }

    #[test]
    fn tall_project_cards_preserve_the_corner_art_across_chat_counts() {
        let mut g = Graphics {
            base: 1,
            protocol: Protocol::Kitty,
            ..Default::default()
        };
        for height in [6, 9, 12, 60] {
            g.begin();
            let rect = Rect::new(1, 5, 30, height);
            assert!(g.skin(0, "rail", "card", rect));
            assert_eq!(g.next.len(), 9);
            assert_eq!(g.next[2].area, Rect::new(21, 5, 10, 1));
            assert_eq!(g.next[2].crop, Some(Rect::new(304, 0, 152, 52)));
            for (i, p) in g.next.iter().enumerate() {
                assert_eq!(p.area.intersection(rect), p.area);
                assert!(g.next[..i].iter().all(|old| !old.area.intersects(p.area)));
            }
            assert_eq!(
                g.next.iter().map(|p| p.area.area()).sum::<u32>(),
                rect.area()
            );
        }
    }

    #[test]
    fn resize_replays_crops_without_reuploading_or_erasing_live_text() {
        let mut g = Graphics {
            base: 1,
            protocol: Protocol::Kitty,
            ..Default::default()
        };
        let area = Rect::new(1, 2, 48, 5);
        let mut buf = Buffer::empty(area);
        buf[(10, 4)].set_symbol("雨");
        let initial = buf.clone();
        let mut bytes = Vec::new();
        for resize in [false, true] {
            g.begin();
            assert!(g.skin(0, "composer", "typing", area));
            g.reserve(&mut buf, resize);
            assert_eq!(buf, initial);
            bytes.clear();
            g.sync(&mut bytes).unwrap();
            let commands = std::str::from_utf8(&bytes).unwrap();
            assert_eq!(commands.matches("a=t,").count(), usize::from(!resize));
            assert_eq!(commands.matches("a=p,").count(), 9);
            assert_eq!(commands.matches("z=-2,x=").count(), 9);
        }
        g.begin();
        g.reserve(&mut buf, false);
        bytes.clear();
        g.sync(&mut bytes).unwrap();
        assert_eq!(
            std::str::from_utf8(&bytes).unwrap().matches("d=i,").count(),
            9
        );
    }

    #[test]
    fn portraits_and_buttons_share_a_canvas_in_both_modes() {
        for i in 0..9 {
            for compact in [false, true] {
                for role in [
                    "avatar",
                    "voice",
                    "send",
                    "listening",
                    "attach",
                    "attach-marked",
                    "engine-claude",
                    "engine-codex",
                    "engine-claude-open",
                    "engine-codex-open",
                    "stop",
                ] {
                    for state in ["idle", "hover", "focus", "pressed"] {
                        let bytes = image(tile(i, role, state, compact));
                        let w = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
                        let h = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
                        assert_eq!((w, h), if compact { (102, 153) } else { (204, 204) });
                    }
                }
            }
        }
        assert_eq!(tile(9, "avatar", "idle", false), COUNT);
        assert_eq!(tile(0, "unknown", "idle", false), COUNT);
    }
}
