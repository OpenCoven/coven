//! Media is read only from the selected repository's pinned tree. The UI
//! owns one preview and never waits for network or decoding on a keypress.
use super::{
    graphics::{Graphics, Protocol},
    review, Project, R,
};
use image::{ImageReader, RgbaImage};
use std::{
    io::{Cursor, Read, Seek, Write},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

const FPS: usize = 8;
const MAX_FRAMES: usize = 30 * FPS;
const FRAME_MS: u64 = 1000 / FPS as u64;
const BAD: &str = "Unsupported or damaged media · o GitHub";
const LIMIT: &str = "Media too complex for preview · o GitHub";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    Image,
    Svg,
    Gif,
    Video(&'static str),
}

impl Kind {
    pub fn of(path: &str) -> Option<Self> {
        let ext = path.rsplit_once('.')?.1;
        if ext.len() > 5 {
            return None;
        }
        Some(match ext.to_ascii_lowercase().as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "bmp" => Self::Image,
            "svg" => Self::Svg,
            "gif" => Self::Gif,
            "mp4" | "m4v" | "mov" => Self::Video("mov"),
            "mkv" | "webm" => Self::Video("matroska"),
            "avi" => Self::Video("avi"),
            _ => return None,
        })
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Video(_) => "Video",
            Self::Gif => "GIF",
            Self::Svg => "SVG",
            Self::Image => "Image",
        }
    }
}

// Reject URLs, data, network paths and traversal outside the repo. The
// resulting path must still match a blob from the pinned Git tree.
pub(super) fn reference(file: &str, line: &str, paths: &[(String, String)]) -> Option<usize> {
    use regex::Regex;
    use std::sync::LazyLock;
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"(?i)(?:!?\[[^\]]*\]\(\s*<?([^\s)>]+)|<(?:img|video|source)\s+[^>]*?\bsrc\s*=\s*["']([^"']+))"#
    ).unwrap()
    });
    for part in line.split('`').step_by(2) {
        for caps in LINK.captures_iter(part) {
            let Some(raw) = caps.get(1).or_else(|| caps.get(2)) else {
                continue;
            };
            let raw = raw.as_str().split(['?', '#']).next().unwrap_or_default();
            let Ok(path) = percent_encoding::percent_decode_str(raw).decode_utf8() else {
                continue;
            };
            if path.contains([':', '\\']) || path.starts_with("//") || Kind::of(&path).is_none() {
                continue;
            }
            let mut parts = if path.starts_with('/') {
                vec![]
            } else {
                file.rsplit_once('/')
                    .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect())
            };
            let mut valid = true;
            for item in path.split('/') {
                match item {
                    "." | "" => (),
                    ".." => {
                        if parts.pop().is_none() {
                            valid = false;
                            break;
                        }
                    }
                    _ => parts.push(item),
                }
            }
            if valid {
                let name = parts.join("/");
                if let Ok(i) = paths.binary_search_by(|p| p.0.cmp(&name)) {
                    return Some(i);
                }
            }
        }
    }
    None
}

struct Frame {
    pixels: Arc<RgbaImage>,
    delay: Duration,
}

pub(super) struct Clip {
    frames: Vec<Frame>,
    truncated: bool,
}

impl Clip {
    fn still(pixels: RgbaImage) -> Self {
        Self {
            frames: vec![Frame {
                pixels: Arc::new(pixels),
                delay: Duration::ZERO,
            }],
            truncated: false,
        }
    }
    fn animation(mut frames: Vec<Frame>) -> R<Self> {
        if frames.is_empty() {
            return Err(BAD.into());
        }
        let truncated = frames.len() > MAX_FRAMES;
        frames.truncate(MAX_FRAMES);
        Ok(Self { frames, truncated })
    }
}

pub(super) struct Player {
    pub graphics: Graphics,
    pub kind: Kind,
    pub back: Option<String>,
    pub playing: bool,
    pub error: Option<String>,
    clip: Option<Clip>,
    pub index: usize,
    since: Instant,
    pending: Option<mpsc::Receiver<R<Clip>>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Player {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Player {
    pub fn load(
        project: Project,
        rev: String,
        name: String,
        id: String,
        kind: Kind,
        back: Option<String>,
    ) -> Self {
        let protocol = Protocol::detect();
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let result = if ACTIVE
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                    (n < 2).then_some(n + 1)
                })
                .is_ok()
            {
                struct Slot;
                impl Drop for Slot {
                    fn drop(&mut self) {
                        ACTIVE.fetch_sub(1, Ordering::Relaxed);
                    }
                }
                let _slot = Slot;
                review::media_file(&project, &rev, &name, &id, &flag)
                    .and_then(|data| decode(kind, &data, &flag, protocol != Protocol::Cells))
            } else {
                Err("Previous previews still finishing · R Retry".into())
            };
            let _ = tx.send(result);
        });
        let mut graphics = Graphics::new(protocol);
        graphics.view.full = true;
        Self {
            graphics,
            kind,
            back,
            playing: false,
            error: None,
            clip: None,
            index: 0,
            since: Instant::now(),
            pending: Some(rx),
            cancel,
        }
    }
    pub fn loading(&self) -> bool {
        self.pending.is_some() || self.graphics.pending()
    }
    pub fn animated(&self) -> bool {
        self.clip.as_ref().is_some_and(|c| c.frames.len() > 1)
    }
    pub fn frame(&self) -> Option<Arc<RgbaImage>> {
        Some(self.clip.as_ref()?.frames[self.index].pixels.clone())
    }
    pub fn toggle(&mut self) {
        if self.animated() {
            if !self.playing
                && self
                    .clip
                    .as_ref()
                    .is_some_and(|c| self.index + 1 == c.frames.len())
            {
                self.index = 0;
            }
            self.playing = !self.playing;
            self.since = Instant::now();
        }
    }
    pub fn step(&mut self, delta: isize) {
        if let Some(clip) = &self.clip {
            self.playing = false;
            self.index = self
                .index
                .saturating_add_signed(delta)
                .min(clip.frames.len() - 1);
        }
    }
    pub fn poll(&mut self, now: Instant) -> bool {
        if let Some(rx) = &self.pending {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => Err(BAD.into()),
                Err(mpsc::TryRecvError::Empty) => return false,
            };
            self.pending = None;
            match result {
                Ok(clip) => self.clip = Some(clip),
                Err(error) => self.error = Some(error),
            }
            return true;
        }
        let converted = self.graphics.poll();
        let Some(clip) = &self.clip else { return false };
        if !self.playing {
            return converted;
        }
        let before = self.index;
        while now.saturating_duration_since(self.since) >= clip.frames[self.index].delay {
            self.since += clip.frames[self.index].delay;
            if self.index + 1 == clip.frames.len() {
                self.playing = false;
                break;
            }
            self.index += 1;
        }
        converted || self.index != before || !self.playing
    }
    pub fn status(&self) -> String {
        let label = self.kind.label();
        if self.clip.is_none() {
            return format!("Loading {label}…");
        }
        let view = self.graphics.view;
        let zoom = if view.zoomed() {
            format!("{}×", view.scale())
        } else {
            "Fit".into()
        };
        let method = self.graphics.protocol.label();
        if !self.animated() {
            return format!("{label}  ·  {zoom}  ·  {method}");
        }
        format!(
            "{label}  {}  {}  ·  {zoom}  ·  {method}",
            self.playback_state(),
            self.timeline()
        )
    }

    pub fn playback_state(&self) -> &'static str {
        if self.playing {
            "Playing"
        } else if self
            .clip
            .as_ref()
            .is_some_and(|clip| self.index + 1 == clip.frames.len())
        {
            "End"
        } else {
            "Paused"
        }
    }

    pub fn timeline(&self) -> String {
        let Some(clip) = &self.clip else {
            return String::new();
        };
        let time = |n: usize| {
            clip.frames[..n]
                .iter()
                .map(|f| f.delay)
                .sum::<Duration>()
                .as_secs_f32()
        };
        let cap = if clip.truncated { "  ·  Preview" } else { "" };
        let elapsed = if self.playback_state() == "End" {
            clip.frames.len()
        } else {
            self.index
        };
        format!("{:.1}/{:.1}s{cap}", time(elapsed), time(clip.frames.len()))
    }
}

fn decode(kind: Kind, data: &[u8], cancel: &AtomicBool, native: bool) -> R<Clip> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Cancelled".into());
    }
    if data.starts_with(b"version https://git-lfs.github.com/spec/") {
        return Err("Git LFS pointer · o GitHub".into());
    }
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 << 20);
    match kind {
        Kind::Video(format) => video(format, data, cancel, native),
        Kind::Svg => svg(data, if native { 1600.0 } else { 768.0 }),
        Kind::Gif => {
            use image::{AnimationDecoder, ImageDecoder};
            let mut decoder =
                image::codecs::gif::GifDecoder::new(Cursor::new(data)).map_err(|_| BAD)?;
            decoder.set_limits(limits).map_err(|_| LIMIT)?;
            let (w, h) = decoder.dimensions();
            if u64::from(w) * u64::from(h) > 4_194_304 {
                return Err(LIMIT.into());
            }
            let mut frames = vec![];
            let mut work = 0u64;
            for frame in decoder.into_frames().take(MAX_FRAMES + 1) {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Cancelled".into());
                }
                let frame = frame.map_err(|_| BAD)?;
                work += u64::from(w) * u64::from(h);
                if work > 160_000_000 {
                    return Err(LIMIT.into());
                }
                let delay = Duration::from(frame.delay())
                    .clamp(Duration::from_millis(40), Duration::from_secs(10));
                let mut pixels = frame.into_buffer();
                let (mw, mh) = if native { (400, 256) } else { (192, 144) };
                if w > mw || h > mh {
                    pixels = image::DynamicImage::ImageRgba8(pixels)
                        .thumbnail(mw, mh)
                        .into_rgba8();
                }
                frames.push(Frame {
                    pixels: Arc::new(pixels),
                    delay,
                });
            }
            Clip::animation(frames)
        }
        Kind::Image => {
            let mut reader = ImageReader::new(Cursor::new(data))
                .with_guessed_format()
                .map_err(|_| BAD)?;
            reader.limits(limits);
            let mut img = reader.decode().map_err(|_| BAD)?;
            let edge = if native { 3072 } else { 1280 };
            if img.width() > edge || img.height() > edge {
                img = img.thumbnail(edge, edge);
            }
            Ok(Clip::still(img.into_rgba8()))
        }
    }
}

fn svg(data: &[u8], edge: f32) -> R<Clip> {
    use resvg::{tiny_skia, usvg};
    if data.len() > 512 * 1024 {
        return Err(LIMIT.into());
    }
    let text = std::str::from_utf8(data).map_err(|_| BAD)?;
    let doc = usvg::roxmltree::Document::parse(text).map_err(|_| BAD)?;
    if doc.descendants().take(8001).count() > 8000
        || doc.descendants().any(|n| {
            n.ancestors().take(65).count() > 64
                || matches!(
                    n.tag_name().name(),
                    "filter" | "pattern" | "image" | "script" | "foreignObject" | "use" | "marker"
                )
        })
    {
        return Err(LIMIT.into());
    }
    let opt = usvg::Options {
        image_href_resolver: usvg::ImageHrefResolver {
            resolve_data: Box::new(|_, _, _| None),
            resolve_string: Box::new(|_, _| None),
        },
        ..Default::default()
    };
    let tree = usvg::Tree::from_xmltree(&doc, &opt).map_err(|_| BAD)?;
    let size = tree.size();
    let scale = (edge / size.width()).min(edge / size.height());
    let mut map = tiny_skia::Pixmap::new(
        (size.width() * scale).round().max(1.0) as u32,
        (size.height() * scale).round().max(1.0) as u32,
    )
    .ok_or(LIMIT)?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut map.as_mut(),
    );
    let img = RgbaImage::from_fn(map.width(), map.height(), |x, y| {
        let c = map.pixel(x, y).unwrap().demultiply();
        image::Rgba([c.red(), c.green(), c.blue(), c.alpha()])
    });
    Ok(Clip::still(img))
}

// Feed only the anonymous, seekable descriptor. No remote path or URL is
// passed to FFmpeg. Bound the output even for very long or high-rate clips.
fn video(format: &str, data: &[u8], cancel: &AtomicBool, native: bool) -> R<Clip> {
    const NEED: &str = "Video needs FFmpeg with fd support · o GitHub";
    let exe = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let ffmpeg = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .map(|p| p.join(exe))
        .find(|p| p.is_file())
        .ok_or(NEED)?;
    let mut input = tempfile::tempfile().map_err(|_| BAD)?;
    input
        .write_all(data)
        .and_then(|_| input.rewind())
        .map_err(|_| BAD)?;
    let mut output = tempfile::tempfile().map_err(|_| BAD)?;
    let (mw, mh) = if native { (480, 270) } else { (192, 144) };
    let mut child = Command::new(ffmpeg)
        .env_clear()
        .current_dir(std::env::temp_dir())
        .args([
            "-v",
            "error",
            "-nostdin",
            "-max_alloc",
            "67108864",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-protocol_whitelist",
            "fd",
            "-max_pixels",
            "16777216",
            "-f",
            format,
            "-fd",
            "0",
            "-i",
            "fd:",
            "-an",
            "-sn",
            "-dn",
            "-map",
            "0:v:0",
            "-vf",
            &format!("fps={FPS},scale={mw}:{mh}:force_original_aspect_ratio=decrease"),
            "-frames:v",
            &(MAX_FRAMES + 1).to_string(),
            "-threads",
            "1",
            "-c:v",
            "ppm",
            "-f",
            "image2pipe",
            "pipe:1",
        ])
        .stdin(input)
        .stdout(output.try_clone().map_err(|_| BAD)?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| NEED)?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => {
                return Err("Cannot decode video · check FFmpeg fd support · o GitHub".into())
            }
            Ok(None)
                if !cancel.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(12) =>
            {
                std::thread::sleep(Duration::from_millis(25))
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(LIMIT.into());
            }
        }
    }
    output.rewind().map_err(|_| BAD)?;
    ppm(std::io::BufReader::new(output), mw, mh)
}

// Read one bounded PPM at a time so the higher resolution preview never
// holds a second complete copy of the movie in memory.
fn ppm(mut data: impl std::io::BufRead, mw: u32, mh: u32) -> R<Clip> {
    let mut frames = vec![];
    while !data.fill_buf().map_err(|_| BAD)?.is_empty() && frames.len() <= MAX_FRAMES {
        let mut header = String::new();
        let mut bounded = data.by_ref().take(48);
        for _ in 0..3 {
            std::io::BufRead::read_line(&mut bounded, &mut header).map_err(|_| BAD)?;
        }
        let (w, h) = header
            .strip_prefix("P6\n")
            .and_then(|s| s.strip_suffix("\n255\n"))
            .and_then(|s| s.split_once(' '))
            .ok_or(BAD)?;
        let w = w.parse::<u32>().map_err(|_| BAD)?;
        let h = h.parse::<u32>().map_err(|_| BAD)?;
        if !(1..=mw).contains(&w) || !(1..=mh).contains(&h) {
            return Err(BAD.into());
        }
        let mut rgb = vec![0; (w * h * 3) as usize];
        data.read_exact(&mut rgb).map_err(|_| BAD)?;
        let mut pixels = RgbaImage::new(w, h);
        for (to, from) in pixels.pixels_mut().zip(rgb.as_chunks::<3>().0) {
            *to = image::Rgba([from[0], from[1], from[2], 255]);
        }
        frames.push(Frame {
            pixels: Arc::new(pixels),
            delay: Duration::from_millis(FRAME_MS),
        });
    }
    Clip::animation(frames)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_repaints_native_media_after_zoom_help_and_return_to_chat() {
        use super::super::super::Browser;
        use super::super::{graphics::Display, Reader};
        use crossterm::event::{Event, KeyCode as K};
        use ratatui::{backend::TestBackend, Terminal};
        let mut reader = Reader::new("OpenCoven/coven".parse().unwrap());
        reader.loaded[0] = true;
        reader.file = "image.png".into();
        reader.player = Some(Player {
            graphics: Graphics::new(Protocol::Kitty),
            kind: Kind::Image,
            back: None,
            playing: false,
            error: None,
            clip: Some(Clip::still(RgbaImage::from_fn(120, 80, |x, y| {
                image::Rgba([x as u8, y as u8, 180, 255])
            }))),
            index: 0,
            since: Instant::now(),
            pending: None,
            cancel: Default::default(),
        });
        let mut browser = Browser {
            open: true,
            repo_reader: Some(Box::new(reader)),
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(122, 34)).unwrap();
        let mut display = Display::default();
        let mut render = |key: Option<K>| {
            if let Some(k) = key {
                browser.event(Event::Key(k.into()));
            }
            let start = Instant::now();
            let mut out = vec![];
            loop {
                terminal
                    .draw(|f| {
                        if browser.open {
                            browser.render(f, false, false)
                        }
                    })
                    .unwrap();
                browser.paint_media(&mut display, &mut out, false).unwrap();
                if !browser.needs_poll() {
                    break;
                }
                // Hang guard only. Completion is signalled by the encoder.
                while !browser.poll() {
                    assert!(
                        start.elapsed() < Duration::from_secs(30),
                        "no frame after {:?}",
                        start.elapsed()
                    );
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            String::from_utf8(out).unwrap()
        };
        let initial = render(None);
        assert!(initial.contains("_Ga=T"));
        assert!(render(None).is_empty());
        let full = render(Some(K::Char('f')));
        assert!(full.contains("_Ga=T"));
        let zoomed = render(Some(K::Char('+')));
        let panned = render(Some(K::Right));
        assert!(zoomed.contains("_Ga=T") && panned.contains("_Ga=T"));
        assert_ne!(zoomed, panned);
        let fit = render(Some(K::Char('0')));
        assert!(fit.contains("_Ga=T"));
        assert_eq!(fit, full);
        let hidden = render(Some(K::Char('?')));
        assert!(hidden.contains("_Ga=d") && !hidden.contains("_Ga=T"));
        assert!(render(Some(K::Esc)).contains("_Ga=T"));
        assert!(render(Some(K::Esc)).contains("_Ga=T"));
        assert!(render(Some(K::F(2))).contains("_Ga=d"));
        assert!(!browser.open && !browser.needs_poll());
    }

    #[test]
    fn resolves_only_tree_media_outside_code() {
        let paths = vec![
            ("art/one shot.PNG".into(), String::new()),
            ("docs/demo.webm".into(), String::new()),
        ];
        let check = |s| reference("docs/guide.md", s, &paths);
        assert_eq!(check("![art](../art/one%20shot.PNG?raw=true)"), Some(0));
        assert_eq!(check("<video controls src='./demo.webm'>"), Some(1));
        assert_eq!(check("[watch](/docs/demo.webm)"), Some(1));
        for line in [
            "`![demo](demo.webm)`",
            "![](../../docs/demo.webm)",
            "![](//docs/demo.webm)",
            "![](https://docs/demo.webm)",
            "![bad](missing.jpg)",
            "[text](guide.md)",
        ] {
            assert_eq!(check(line), None, "{line}");
        }
    }
    #[test]
    fn images_keep_alpha_and_cannot_resolve_external_svg_resources() {
        let flag = AtomicBool::new(false);
        let mut bytes = Cursor::new(Vec::new());
        let pix = image::Rgba([10, 40, 70, 120]);
        RgbaImage::from_pixel(2, 1, pix)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let png = decode(Kind::Image, bytes.get_ref(), &flag, true).unwrap();
        assert_eq!(*png.frames[0].pixels.get_pixel(1, 0), pix);
        let vector=br#"<svg xmlns="http://www.w3.org/2000/svg" width="12" height="6"><rect width="10" height="5" fill="red"/></svg>"#;
        assert_eq!(
            svg(vector, 512.0).unwrap().frames[0].pixels.dimensions(),
            (512, 256)
        );
        assert!(svg(
            br#"<svg xmlns="http://www.w3.org/2000/svg"><image href="file:///other.png"/></svg>"#,
            512.0
        )
        .is_err());
        assert!(decode(Kind::Image, b"bad", &flag, true).is_err());
        flag.store(true, Ordering::Relaxed);
        assert!(decode(Kind::Image, bytes.get_ref(), &flag, true).is_err());
    }
    #[test]
    fn gif_plays_pauses_steps_and_replays_without_a_timer_thread() {
        let mut bytes = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut bytes);
            for n in [0, 255] {
                let px = RgbaImage::from_pixel(2, 2, image::Rgba([n, 0, 0, 255]));
                encoder
                    .encode_frame(image::Frame::from_parts(
                        px,
                        0,
                        0,
                        image::Delay::from_numer_denom_ms(100, 1),
                    ))
                    .unwrap();
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        tx.send(decode(Kind::Gif, &bytes, &cancel, true)).unwrap();
        let mut p = Player {
            graphics: Graphics::default(),
            kind: Kind::Gif,
            back: None,
            playing: false,
            error: None,
            clip: None,
            index: 0,
            since: Instant::now(),
            pending: Some(rx),
            cancel: cancel.clone(),
        };
        assert!(p.poll(Instant::now()));
        assert!(!p.playing && p.animated());
        p.toggle();
        assert!(p.poll(p.since + Duration::from_millis(100)));
        assert_eq!(p.frame().unwrap()[(0, 0)][0], 255);
        assert!(p.poll(p.since + Duration::from_millis(100)));
        assert!(!p.playing);
        p.toggle();
        assert!(p.playing && p.index == 0);
        p.step(1);
        assert!(!p.playing && p.index == 1);
        // Exercise an actual decoded GIF in the same viewer as video.
        use super::super::{Reader, K};
        use crossterm::event::{Event, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        use ratatui::{backend::TestBackend, Terminal};
        let mut reader = Reader::new("OpenCoven/coven".parse().unwrap());
        reader.file = "demo.gif".into();
        reader.read = true;
        p.graphics.view.full = true;
        reader.player = Some(p);
        let mut terminal = Terminal::new(TestBackend::new(95, 24)).unwrap();
        let click = |x, y| {
            Event::Mouse(MouseEvent {
                column: x,
                row: y,
                kind: MouseEventKind::Down(MouseButton::Left),
                modifiers: KeyModifiers::NONE,
            })
        };
        terminal.draw(|f| reader.render(f)).unwrap();
        reader.event(click(47, 10));
        assert!(reader.player.as_ref().unwrap().playing);
        terminal.draw(|f| reader.render(f)).unwrap();
        reader.event(click(90, 23));
        assert!(!reader.player.as_ref().unwrap().playing);
        reader.event(Event::Key(K::Esc.into()));
        assert!(!reader.read);
        drop(reader);
        assert!(cancel.load(Ordering::Relaxed));
    }
    #[test]
    fn video_frames_preserve_binary_whitespace_and_cap_decoded_output() {
        let frame = b"P6\n1 1\n255\n \n\0";
        let clip = ppm(frame.repeat(MAX_FRAMES + 1).as_slice(), 192, 144).unwrap();
        assert!(clip.truncated);
        assert_eq!(clip.frames.len(), MAX_FRAMES);
        assert_eq!(clip.frames[0].pixels[(0, 0)].0, [32, 10, 0, 255]);
        assert!(ppm(b"P6\n8192 8192\n255\n".as_slice(), 192, 144).is_err());
        assert!(ppm(&frame[..frame.len() - 1], 192, 144).is_err());
    }
}
