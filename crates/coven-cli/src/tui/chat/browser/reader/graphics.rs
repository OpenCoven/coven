//! Terminal graphics for the GitHub reader. Only pixels re-encoded here and
//! integer coordinates are ever placed into terminal control sequences.
use crate::theme::{self, TerminalMode};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{imageops, GenericImageView, ImageEncoder, RgbaImage};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
};
use std::{
    fmt::Write as _,
    io::{self, Write},
    sync::{mpsc, Arc},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui::chat) enum Protocol {
    #[default]
    Cells,
    Kitty,
    Iterm,
    Sixel,
}

impl Protocol {
    pub fn detect() -> Self {
        if theme::mode() == TerminalMode::NoColor {
            return Self::Cells;
        }
        Self::choose(|k| std::env::var(k).unwrap_or_default())
    }
    fn choose(env: impl Fn(&str) -> String) -> Self {
        let term = env("TERM").to_ascii_lowercase();
        let app = env("TERM_PROGRAM").to_ascii_lowercase();
        if !env("TMUX").is_empty()
            || !env("STY").is_empty()
            || term.starts_with("screen")
            || term.starts_with("tmux")
            || term == "dumb"
        {
            return Self::Cells;
        }
        match env("COVEN_TUI_GRAPHICS").to_ascii_lowercase().as_str() {
            "kitty" => return Self::Kitty,
            "iterm" | "iterm2" => return Self::Iterm,
            "sixel" => return Self::Sixel,
            "" | "auto" => {}
            _ => return Self::Cells,
        }
        // Do not probe stdin. Replies can race with keyboard input, including
        // a user's first pasted message, on terminals that forward queries.
        if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty")
            || matches!(app.as_str(), "kitty" | "ghostty")
            || !env("KITTY_WINDOW_ID").is_empty()
        {
            Self::Kitty
        } else if matches!(
            app.as_str(),
            "iterm.app"
                | "iterm2"
                | "wezterm"
                | "warpterminal"
                | "warp"
                | "castcodes"
                | "cast-codes"
        ) || env("LC_TERMINAL") == "iTerm2"
            || !env("WEZTERM_PANE").is_empty()
        {
            Self::Iterm
        } else if term.contains("sixel")
            || matches!(term.as_str(), "foot" | "foot-extra" | "mlterm" | "contour")
        {
            Self::Sixel
        } else {
            Self::Cells
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Kitty => "Kitty",
            Self::Iterm => "iTerm",
            Self::Sixel => "Sixel",
            Self::Cells => "Cells",
        }
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct View {
    pub full: bool,
    zoom: u8,
    // Pan offsets in tenths of the cropped window from the centre.
    x: i16,
    y: i16,
}
impl View {
    pub fn zoomed(self) -> bool {
        self.zoom != 0
    }
    pub fn scale(self) -> u32 {
        1 << self.zoom
    }
    pub fn change(&mut self, delta: i8) {
        self.zoom = self.zoom.saturating_add_signed(delta).min(4);
        self.pan(0, 0);
    }
    pub fn reset(&mut self) {
        self.zoom = 0;
        self.pan(0, 0);
    }
    pub fn pan(&mut self, dx: i16, dy: i16) {
        let bound = (self.scale() as i16 - 1) * 5;
        self.x = (self.x + dx).clamp(-bound, bound);
        self.y = (self.y + dy).clamp(-bound, bound);
    }
    // Crop the original, never a previous zoom level. Panning to either
    // limit reaches the last pixel even when dimensions are odd.
    fn crop(self, w: u32, h: u32) -> (u32, u32, u32, u32) {
        let axis = |size: u32, offset: i16| {
            let scale = self.scale();
            let length = size.div_ceil(scale);
            let bound = (scale - 1) * 5;
            let start =
                (size - length) * (bound as i32 + offset as i32) as u32 / (2 * bound).max(1);
            (start, length)
        };
        let (x, w) = axis(w, self.x);
        let (y, h) = axis(h, self.y);
        (x, y, w, h)
    }
    pub fn portion(self, img: &RgbaImage) -> image::SubImage<&RgbaImage> {
        let (x, y, w, h) = self.crop(img.width(), img.height());
        imageops::crop_imm(img, x, y, w, h)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Request {
    index: usize,
    view: View,
    area: Rect,
    cell: (u32, u32),
}

impl Request {
    fn fit(self, w: u32, h: u32, proto: Protocol) -> Option<(Rect, u32, u32)> {
        let r = self.area;
        let (cw, ch) = self.cell;
        // SIXEL encodes vertical strips of six pixels. Reserve the complete
        // last strip even when an image ends partway through a text row.
        let band = if proto == Protocol::Sixel { 6 } else { 1 };
        let max_h = u32::from(r.height) * ch / band * band;
        if max_h == 0 || r.width == 0 {
            return None;
        }
        let scale = (u32::from(r.width) * cw) as f64 / w as f64;
        let mut scale = scale.min(max_h as f64 / h as f64);
        if proto == Protocol::Sixel {
            scale = scale.min((3_000_000.0 / (w as f64 * h as f64)).sqrt());
        }
        let pw = ((w as f64 * scale).round() as u32).max(1);
        let ph = ((h as f64 * scale).round() as u32).max(1);
        let cols = pw.div_ceil(cw) as u16;
        let rows = (ph.div_ceil(band) * band).div_ceil(ch) as u16;
        Some((
            Rect::new(
                r.x + (r.width - cols) / 2,
                r.y + (r.height - rows) / 2,
                cols,
                rows,
            ),
            pw,
            ph,
        ))
    }
}

#[derive(Clone)]
pub(in crate::tui::chat) struct Packet {
    area: Rect,
    protocol: Protocol,
    data: Arc<str>,
}

fn encode(req: Request, proto: Protocol, img: &RgbaImage) -> Option<Packet> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let part = req.view.portion(img);
    let (area, pw, ph) = req.fit(part.width(), part.height(), proto)?;
    // Cell-sized Kitty/iTerm placements let the terminal scale the pixels.
    // SIXEL uses absolute pixel coordinates and has no scaling primitive.
    let (w, h) = if proto == Protocol::Sixel || part.width() > pw || part.height() > ph {
        (pw, ph)
    } else {
        (part.width(), part.height())
    };
    let scaled;
    let pixels = if (w, h) != img.dimensions() || req.view.zoomed() {
        scaled = imageops::resize(&*part, w.max(1), h.max(1), imageops::FilterType::Triangle);
        &scaled
    } else {
        img
    };
    if proto == Protocol::Sixel {
        let data = icy_sixel::sixel_encode(
            pixels,
            w as usize,
            h as usize,
            &icy_sixel::EncodeOptions {
                diffusion: 0.0,
                ..Default::default()
            },
        )
        .ok()?;
        return Some(Packet {
            area,
            protocol: proto,
            data: data.into(),
        });
    }
    let mut png = vec![];
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Sub)
        .write_image(pixels, w, h, image::ExtendedColorType::Rgba8)
        .ok()?;
    let mut out = String::new();
    let (cols, rows) = (area.width, area.height);
    match proto {
        Protocol::Kitty => {
            // q=2 suppresses replies. 3072 source bytes = 4096 base64 bytes.
            let id = std::process::id();
            let mut chunks = png.chunks(3072).peekable();
            while let Some(chunk) = chunks.next() {
                if out.is_empty() {
                    write!(out, "\x1b_Ga=T,f=100,t=d,i={id},c={cols},r={rows},C=1,q=2,").ok()?;
                } else {
                    out.push_str("\x1b_Gq=2,");
                }
                out.push_str(if chunks.peek().is_some() {
                    "m=1;"
                } else {
                    "m=0;"
                });
                STANDARD.encode_string(chunk, &mut out);
                out.push_str("\x1b\\");
            }
        }
        Protocol::Iterm => {
            write!(out,"\x1b]1337;File=inline=1;size={};width={cols};height={rows};preserveAspectRatio=1;doNotMoveCursor=1:",png.len()).ok()?;
            STANDARD.encode_string(&png, &mut out);
            out.push('\x07');
        }
        _ => return None,
    }
    Some(Packet {
        area,
        protocol: proto,
        data: out.into(),
    })
}

// One outstanding conversion, one cached frame. Resize and seek can supersede
// work without queueing expensive encodes or putting them on the input thread.
#[derive(Default)]
pub(super) struct Graphics {
    pub protocol: Protocol,
    pub view: View,
    pending: Option<mpsc::Receiver<(Request, Option<Packet>)>>,
    cache: Option<(Request, Packet)>,
}

impl Graphics {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            ..Default::default()
        }
    }
    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &self.pending else {
            return false;
        };
        match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => return false,
            Ok((req, Some(packet))) => self.cache = Some((req, packet)),
            _ => {
                self.protocol = Protocol::Cells;
                self.cache = None;
            }
        }
        self.pending = None;
        true
    }
    pub fn draw(
        &mut self,
        buf: &mut Buffer,
        area: Rect,
        frame: &Arc<RgbaImage>,
        index: usize,
        playing: bool,
    ) -> Option<Packet> {
        let size = crossterm::terminal::window_size().ok();
        let cell = size
            .and_then(|s| {
                Some((
                    s.width.checked_div(s.columns)? as u32,
                    s.height.checked_div(s.rows)? as u32,
                ))
            })
            .filter(|&(x, y)| (2..=128).contains(&x) && (4..=256).contains(&y))
            .unwrap_or((8, 16));
        let request = Request {
            index,
            area,
            cell,
            view: self.view,
        };
        let exact = self.cache.as_ref().is_some_and(|(r, _)| *r == request);
        if !exact && !self.pending() {
            let img = frame.clone();
            let proto = self.protocol;
            let (tx, rx) = mpsc::sync_channel(1);
            self.pending = Some(rx);
            std::thread::spawn(move || {
                let _ = tx.send((request, encode(request, proto, &img)));
            });
        }
        let (prev, packet) = self.cache.as_ref()?;
        if !(exact || playing && prev.area == area && prev.view == self.view && prev.cell == cell) {
            return None;
        }
        for pos in packet.area.positions() {
            buf[pos].set_diff_option(CellDiffOption::Skip);
        }
        Some(packet.clone())
    }
}

// The terminal owns placements. Diffing a skipped cell back to an ordinary
// cell repaints it on exit, including when the new cell is just a space.
#[derive(Default)]
pub(in crate::tui::chat) struct Display(Option<Packet>);
impl Display {
    pub fn paint(
        &mut self,
        out: &mut impl Write,
        packet: Option<Packet>,
        force: bool,
    ) -> io::Result<()> {
        if !force
            && self
                .0
                .as_ref()
                .zip(packet.as_ref())
                .is_some_and(|(a, b)| Arc::ptr_eq(&a.data, &b.data))
        {
            return Ok(());
        }
        if self.0.take().is_some_and(|p| p.protocol == Protocol::Kitty) {
            write!(out, "\x1b_Ga=d,d=I,i={},q=2;\x1b\\", std::process::id())?;
        }
        if let Some(p) = packet {
            let r = p.area;
            // Clean transparent regions before painting, save cursor and
            // restore it before crossterm handles the next normal draw.
            write!(out, "\x1b7")?;
            for y in r.top()..r.bottom() {
                write!(out, "\x1b[{};{}H\x1b[{}X", y + 1, r.x + 1, r.width)?;
            }
            write!(out, "\x1b[{};{}H{}\x1b8", r.y + 1, r.x + 1, p.data)?;
            self.0 = Some(p);
        }
        Ok(())
    }
}
impl Drop for Display {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.paint(&mut io::stdout(), None, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> Request {
        Request {
            area: Rect::new(10, 2, 60, 15),
            cell: (8, 16),
            index: 0,
            view: View::default(),
        }
    }
    #[test]
    fn selection_respects_known_terminals_and_safe_fallbacks() {
        let pick = |vars: &[(&str, &str)]| {
            Protocol::choose(|key| {
                vars.iter()
                    .find(|(k, _)| *k == key)
                    .map_or(String::new(), |(_, s)| s.to_string())
            })
        };
        assert_eq!(pick(&[("TERM", "xterm-kitty")]), Protocol::Kitty);
        assert_eq!(pick(&[("TERM_PROGRAM", "ghostty")]), Protocol::Kitty);
        for app in [
            "WarpTerminal",
            "Warp",
            "CastCodes",
            "Cast-Codes",
            "iTerm.app",
            "WezTerm",
        ] {
            assert_eq!(pick(&[("TERM_PROGRAM", app)]), Protocol::Iterm);
        }
        for app in ["WarpTerminal", "CastCodes"] {
            assert_eq!(
                pick(&[("TERM_PROGRAM", app), ("COVEN_TUI_GRAPHICS", "cells")]),
                Protocol::Cells
            );
            assert_eq!(
                pick(&[("TERM_PROGRAM", app), ("TMUX", "1")]),
                Protocol::Cells
            );
            assert_eq!(
                pick(&[("TERM_PROGRAM", app), ("TERM", "xterm-kitty")]),
                Protocol::Kitty
            );
        }
        assert_eq!(pick(&[("TERM", "foot")]), Protocol::Sixel);
        assert_eq!(pick(&[("TERM", "xterm-256color")]), Protocol::Cells);
        assert_eq!(
            pick(&[("TERM", "xterm-kitty"), ("TMUX", "1")]),
            Protocol::Cells
        );
        assert_eq!(
            pick(&[("COVEN_TUI_GRAPHICS", "cells"), ("TERM_PROGRAM", "ghostty")]),
            Protocol::Cells
        );
    }
    #[test]
    fn zoom_and_pan_reach_edges_without_leaving_the_pane() {
        let mut req = request();
        assert_eq!(
            req.fit(1000, 1000, Protocol::Kitty).unwrap(),
            (Rect::new(25, 2, 30, 15), 240, 240)
        );
        for i in 0..10 {
            req.view.change(1);
            assert_eq!(req.view.scale(), 1 << ((i + 1).min(4)));
            req.view.pan(200, 200);
            let (x, y, w, h) = req.view.crop(301, 99);
            assert_eq!((x + w, y + h), (301, 99));
            req.view.pan(-200, -200);
            assert_eq!(req.view.crop(301, 99), (0, 0, w, h));
            assert_eq!(req.view.crop(1, 1), (0, 0, 1, 1));
        }
        req.view.reset();
        assert_eq!(req.view, View::default());
    }
    #[test]
    fn both_png_transports_round_trip_and_kitty_cleans_up_only_its_id() {
        let img = RgbaImage::from_fn(260, 173, |x, y| {
            image::Rgba([x as u8, y as u8, (x * y) as u8, 255])
        });
        let packet = encode(request(), Protocol::Kitty, &img).unwrap();
        let chunks = packet.data.split_terminator("\x1b\\").collect::<Vec<_>>();
        assert!(chunks.len() > 1);
        let mut bytes = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            let (control, body) = chunk.split_once(';').unwrap();
            assert!(control.starts_with("\x1b_G") && control.contains("q=2"));
            assert!(body.len() <= 4096);
            assert_eq!(control.ends_with("m=0"), i + 1 == chunks.len());
            bytes.extend(STANDARD.decode(body).unwrap());
        }
        assert_eq!(image::load_from_memory(&bytes).unwrap().into_rgba8(), img);
        let osc = encode(request(), Protocol::Iterm, &img).unwrap();
        assert!(osc.data.starts_with("\x1b]1337;File=inline=1;"));
        assert_eq!(
            STANDARD
                .decode(osc.data.split_once(':').unwrap().1.trim_end_matches('\x07'))
                .unwrap(),
            bytes
        );
        let mut display = Display::default();
        let mut stream = vec![];
        display
            .paint(&mut stream, Some(packet.clone()), false)
            .unwrap();
        stream.clear();
        display.paint(&mut stream, Some(packet), false).unwrap();
        assert!(stream.is_empty());
        display.paint(&mut stream, None, false).unwrap();
        assert_eq!(
            stream,
            format!("\x1b_Ga=d,d=I,i={},q=2;\x1b\\", std::process::id()).as_bytes()
        );
    }
    #[test]
    fn sixel_round_trips_at_measured_pixel_size() {
        let req = Request {
            area: Rect::new(7, 3, 10, 6),
            cell: (7, 13),
            ..request()
        };
        let img = RgbaImage::from_pixel(90, 45, image::Rgba([20, 40, 255, 255]));
        let packet = encode(req, Protocol::Sixel, &img).unwrap();
        let decoded = icy_sixel::SixelImage::decode(packet.data.as_bytes()).unwrap();
        assert_eq!((decoded.width, decoded.height), (70, 36));
        assert_eq!(packet.area, Rect::new(7, 4, 10, 3));
        let short = Request {
            area: Rect::new(7, 3, 10, 2),
            ..req
        };
        let packet = encode(short, Protocol::Sixel, &img).unwrap();
        let decoded = icy_sixel::SixelImage::decode(packet.data.as_bytes()).unwrap();
        assert_eq!((decoded.width, decoded.height), (48, 24));
        assert_eq!(packet.area, Rect::new(8, 3, 7, 2));
    }
}
