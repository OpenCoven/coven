//! Optional native image layer. Only bundled, fixed-size artwork can become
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
const TILES: [&[u8]; 15] = tiles!(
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

#[derive(Default)]
pub(in crate::tui::chat) struct Graphics {
    protocol: Protocol,
    force: bool,
    base: u32,
    loaded: [bool; TILES.len()],
    front: Vec<(usize, Rect, Color)>,
    next: Vec<(usize, Rect, Color)>,
}

impl Graphics {
    pub(super) fn detect(&mut self) {
        self.protocol = Protocol::detect();
        if matches!(self.protocol, Protocol::Kitty | Protocol::Iterm) {
            // Reserve an unpredictable ID range for this invocation alone.
            self.base = (uuid::Uuid::new_v4().as_u128() as u32 & 0x7fff_fff0) + 1;
        }
    }
    pub(in crate::tui::chat) fn begin(&mut self) {
        self.next.clear();
    }
    // Reserve only visible placements after overlays have been laid out.
    // Ratatui repaints skipped cells when the image moves or disappears.
    pub(in crate::tui::chat) fn reserve(&mut self, buf: &mut Buffer, resized: bool) {
        self.force = resized;
        self.next.retain(|(_, r, _)| r.intersection(buf.area) == *r);
        for (_, r, bg) in &mut self.next {
            *bg = buf[(r.x, r.y)].bg;
            for pos in r.positions() {
                buf[pos].set_diff_option(CellDiffOption::Skip);
            }
        }
    }
    pub(super) fn cover(&mut self, r: Rect) {
        self.next.retain(|(_, b, _)| !r.intersects(*b))
    }
    pub(super) fn push(&mut self, i: usize, r: Rect) -> bool {
        if self.base == 0 || i >= TILES.len() || r.height == 0 || r.width < 2 {
            return false;
        }
        let h = r.height.min(r.width / 2);
        let w = 2 * h;
        self.next.push((
            i,
            Rect::new(r.x + (r.width - w) / 2, r.y + (r.height - h) / 2, w, h),
            Color::Reset,
        ));
        true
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
        for (idx, (i, _, _)) in self.front.iter().enumerate() {
            if self.protocol == Protocol::Kitty
                && (force || self.front.get(idx) != self.next.get(idx))
            {
                write!(
                    updates,
                    "\x1b_Ga=d,d=i,i={},p={},q=2\x1b\\",
                    self.base + *i as u32,
                    idx + 1
                )?;
            }
        }
        for (idx, &(i, r, bg)) in self.next.iter().enumerate() {
            if !force && self.front.get(idx) == self.next.get(idx) {
                continue;
            }
            // Clear the former tile under transparent parts of the next one.
            match bg {
                Color::Rgb(r, g, b) => write!(updates, "\x1b[48;2;{r};{g};{b}m")?,
                Color::Indexed(v) => write!(updates, "\x1b[48;5;{v}m")?,
                _ => write!(updates, "\x1b[49m")?,
            }
            for y in r.top()..r.bottom() {
                write!(updates, "\x1b[{};{}H", y + 1, r.x + 1)?;
                updates.extend(std::iter::repeat_n(b' ', usize::from(r.width)));
            }
            if self.protocol == Protocol::Iterm {
                write!(updates, "\x1b[{};{}H\x1b]1337;File=inline=1;size={};width={};height={};preserveAspectRatio=1;doNotMoveCursor=1:{}\x07",
                    r.y+1, r.x+1, TILES[i].len(), r.width, r.height, STANDARD.encode(TILES[i]))?;
                continue;
            }
            let id = self.base + i as u32;
            if !self.loaded[i] {
                let encoded = STANDARD.encode(TILES[i]);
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
                self.loaded[i] = true;
            }
            write!(
                updates,
                "\x1b[{};{}H\x1b_Ga=p,i={id},p={},q=2,C=1,c={},r={}\x1b\\",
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
        for (i, &loaded) in self.loaded.iter().enumerate() {
            if loaded {
                write!(out, "\x1b_Ga=d,d=I,i={},q=2\x1b\\", self.base + i as u32)?;
            }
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
                let &[(id, placement, _)] = graphics.next.as_slice() else {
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
    fn only_bundled_tiles_are_uploaded_and_unchanged_frames_are_silent() {
        let mut g = Graphics {
            protocol: Protocol::Kitty,
            base: 100,
            ..Default::default()
        };
        let r = Rect::new(3, 4, 6, 3);
        assert!(!g.push(TILES.len(), r));
        let mut bytes = Vec::new();
        for (i, tile) in TILES.iter().enumerate() {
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
            assert_eq!(STANDARD.decode(data).unwrap(), *tile);
            bytes.clear();
            g.sync(&mut bytes).unwrap();
            assert!(bytes.is_empty());
        }
        g.cover(r);
        g.sync(&mut bytes).unwrap();
        g.finish(&mut bytes).unwrap();
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.contains(&format!("d=i,i={},p=1", 99 + TILES.len())));
        assert_eq!(s.matches("d=I,i=").count(), TILES.len());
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
