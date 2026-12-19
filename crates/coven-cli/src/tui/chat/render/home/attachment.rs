//! Project file references. Staged bytes are used only to build a local preview
//! and detect changes. The ordinary chat launch receives the same JSON path
//! description as main-session. It does not gain access to the file.
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Style},
};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const LIMIT: u64 = 4 * 1024 * 1024;
const UNAVAILABLE: &str =
    "Choose a regular project file up to 4 MiB. Hidden files and links are excluded.";
const CHANGED: &str = "Attachment changed or unavailable. Select it again.";

#[derive(Debug, Clone)]
pub(super) struct Attachment {
    root: PathBuf,
    path: String,
    size: usize,
    digest: [u8; 32],
    preview: Option<Thumbnail>,
}

// One bounded file job at a time. An intervening edit cancels delivery
// even if the user subsequently restores the exact same draft.
pub(super) struct Job {
    root: Option<PathBuf>,
    session: Option<String>,
    agent: Option<usize>,
    draft: String,
    pub(super) cancelled: bool,
    worker: std::thread::JoinHandle<Result<Prepared, String>>,
}

enum Prepared {
    Staged(Box<Attachment>),
    Send(String),
}

impl Job {
    pub(super) fn begin(app: &mut super::App, sending: bool) {
        if app.home.attachment_job.is_some() {
            app.home.hint("Finishing previous file check · try again");
            return;
        }
        let root = app.project_root.clone();
        let path = app.home.path.clone();
        let draft = app.input.clone();
        let file = sending.then(|| app.home.file.clone()).flatten();
        let worker = std::thread::Builder::new()
            .name("coven-attachment".into())
            .spawn(move || {
                if let Some(file) = file {
                    file.prompt(root.as_deref(), &draft).map(Prepared::Send)
                } else {
                    stage(root.as_deref(), &path)
                        .map(Box::new)
                        .map(Prepared::Staged)
                }
            });
        let Ok(worker) = worker else {
            app.home.hint("Unable to start file check");
            return;
        };
        app.home.attachment_job = Some(Self {
            root: app.project_root.clone(),
            session: app.active_session_id().map(str::to_owned),
            agent: app.active_agent,
            draft: app.input.clone(),
            cancelled: false,
            worker,
        });
        app.home.hint("Checking project file…");
    }

    pub(super) fn poll(app: &mut super::App) -> bool {
        if !app
            .home
            .attachment_job
            .as_ref()
            .is_some_and(|j| j.worker.is_finished())
        {
            return false;
        }
        let Some(job) = app.home.attachment_job.take() else {
            return false;
        };
        if job.cancelled {
            return false;
        }
        if !super::active(app)
            || !app.can_pick_agent()
            || app.home.drawer
            || job.session.as_deref() != app.active_session_id()
            || job.agent != app.active_agent
            || job.root != app.project_root
            || job.draft != app.input
        {
            app.home.hint("Chat changed · file check cancelled");
            return true;
        }
        match job.worker.join() {
            Ok(Ok(Prepared::Staged(file))) if app.home.menu == super::Menu::File => {
                app.home.file = Some(*file);
                app.home.path.clear();
                app.home.close();
                app.home
                    .hint("Staged project path · Alt+P preview · Esc remove")
            }
            Ok(Ok(Prepared::Send(prompt)))
                if app.home.menu == super::Menu::Closed
                    && app.home.file.is_some()
                    && app.active_agent.is_some() =>
            {
                app.input = prompt;
                app.cursor_pos = app.input.len();
                app.home.file = None;
                app.home.notice = None;
                app.handle_input();
            }
            Ok(Err(reason)) => app.home.hint(reason),
            _ => app.home.hint("File check cancelled"),
        }
        true
    }
}

fn reparse(meta: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

// Match the terminal browser's no-follow project snapshot policy. Never use a
// session's reported cwd as a capability or open a user path via a shell.
fn snapshot(root: &Path, relative: &str) -> Option<Vec<u8>> {
    if root.parent().is_none() || root.canonicalize().ok()? != root {
        return None;
    }
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).ok()?;
    let device = dir.dir_metadata().ok()?.dev();
    let mut names = relative.split('/');
    let file_name = names.next_back()?;
    for name in names {
        dir = dir.open_dir_nofollow(name).ok()?;
        let info = dir.dir_metadata().ok()?;
        if !info.is_dir() || reparse(&info) || info.dev() != device {
            return None;
        }
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = dir.open_with(file_name, &options).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || reparse(&meta)
        || meta.dev() != device
        || meta.nlink() != 1
        || meta.len() > LIMIT
    {
        return None;
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 == meta.len()).then_some(data)
}

pub(super) fn stage(root: Option<&Path>, value: &str) -> Result<Attachment, String> {
    let scope = root.ok_or("Open a project to attach a file.")?;
    let root = scope.canonicalize().map_err(|_| UNAVAILABLE)?;
    let path = Path::new(value);
    let path = if path.is_absolute() {
        path.strip_prefix(&root)
            .or_else(|_| path.strip_prefix(scope))
            .map_err(|_| UNAVAILABLE)?
    } else {
        path
    };
    let path = path
        .to_str()
        .ok_or(UNAVAILABLE)?
        .replace(std::path::MAIN_SEPARATOR, "/");
    if !safe_path(&path) {
        return Err(UNAVAILABLE.into());
    }
    let data = snapshot(&root, &path).ok_or(UNAVAILABLE)?;
    Ok(Attachment {
        root,
        path,
        size: data.len(),
        digest: Sha256::digest(&data).into(),
        preview: Thumbnail::png(&data),
    })
}

impl Attachment {
    pub(super) fn prompt(&self, root: Option<&Path>, draft: &str) -> Result<String, String> {
        let text = draft.trim();
        if text.starts_with(['/', ':']) {
            return Err("Send attachments with a message, not a command.".into());
        }
        if root.and_then(|r| r.canonicalize().ok()).as_ref() != Some(&self.root) {
            return Err(CHANGED.into());
        }
        let payload = serde_json::json!({"attachments":[self.path]});
        let result = crate::main_session_routes::prompt_with_attachments(
            if text.is_empty() {
                "Review this project file."
            } else {
                text
            },
            &payload,
            self.root.to_str(),
        )
        .map_err(|_| CHANGED)?;
        let data = snapshot(&self.root, &self.path).ok_or(CHANGED)?;
        if <[u8; 32]>::from(Sha256::digest(&data)) != self.digest {
            return Err(CHANGED.into());
        }
        Ok(result)
    }
    pub(super) fn label(&self) -> String {
        let kind = Path::new(&self.path)
            .extension()
            .and_then(|s| s.to_str())
            .filter(|s| s.len() <= 8)
            .unwrap_or("file")
            .to_uppercase();
        let size = if self.size < 1024 {
            format!("{} B", self.size)
        } else {
            format!("{} KiB", self.size.div_ceil(1024))
        };
        let dimensions = self
            .preview
            .as_ref()
            .map(|p| format!("{}×{} · ", p.width, p.height))
            .unwrap_or_default();
        format!("{} · {} · {dimensions}{size}", self.path, kind)
    }
    pub(super) fn draw(&self, buf: &mut Buffer, area: Rect) {
        let area = area.intersection(buf.area);
        if area.is_empty() {
            return;
        }
        let mut x = area.x;
        if let Some(p) = &self.preview {
            if area.width >= 18 {
                let h = area.height.min(5);
                let w = (h * 2).min(10);
                for j in 0..h {
                    for i in 0..w {
                        let y = usize::from(j * 5 / h);
                        let k = usize::from(i * 10 / w);
                        buf[(x + i, area.y + j)]
                            .set_char('▀')
                            .set_fg(p.cells[2 * y][k])
                            .set_bg(p.cells[2 * y + 1][k]);
                    }
                }
                x += w + 1;
            }
        }
        let label = self.label();
        let (file, meta) = label.split_once(" · ").unwrap_or((&label, ""));
        let y = area.y + (area.height.saturating_sub(2)) / 2;
        let width = usize::from(area.right() - x);
        buf.set_stringn(x, y, file, width, Style::default().fg(super::INK));
        if y + 1 < area.bottom() {
            buf.set_stringn(x, y + 1, meta, width, Style::default().fg(super::DIM));
        }
    }
}

// A deliberately small, fail-soft PNG subset. Only eight-bit non-interlaced
// RGB and RGBA streams. No metadata decoding or unbounded decompression.
#[derive(Debug, Clone)]
struct Thumbnail {
    width: usize,
    height: usize,
    cells: [[Color; 10]; 10],
}
fn be32(data: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(..4)?.try_into().ok()?))
}
impl Thumbnail {
    fn png(data: &[u8]) -> Option<Self> {
        let mut rest = data.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
        let mut header = None;
        let mut compressed = Vec::new();
        let mut chunks = 0;
        loop {
            chunks += 1;
            if chunks > 4096 {
                return None;
            }
            let n = be32(rest)? as usize;
            let chunk = rest.get(4..8usize.checked_add(n)?)?;
            let mut crc = flate2::Crc::new();
            crc.update(chunk);
            rest = rest.get(8 + n..)?;
            if crc.sum() != be32(rest)? {
                return None;
            }
            rest = rest.get(4..)?;
            let payload = &chunk[4..];
            match &chunk[..4] {
                b"IHDR"
                    if chunks == 1 && n == 13 && payload[8] == 8 && payload[10..] == [0, 0, 0] =>
                {
                    let width = be32(payload)? as usize;
                    let height = be32(&payload[4..])? as usize;
                    let channels = match payload[9] {
                        2 => 3,
                        6 => 4,
                        _ => return None,
                    };
                    if width == 0
                        || height == 0
                        || width > 8192
                        || height > 8192
                        || width * height > 4_194_304
                    {
                        return None;
                    }
                    header = Some((width, height, channels));
                }
                b"IDAT" if header.is_some() => compressed.extend_from_slice(payload),
                b"IEND" if n == 0 && rest.is_empty() => break,
                name if name[0].is_ascii_lowercase() => {}
                _ => return None,
            }
        }
        let (width, height, channels) = header?;
        let stride = width * channels;
        let mut decoder = flate2::read::ZlibDecoder::new(&compressed[..]);
        let mut prev = vec![0u8; stride];
        let mut row = vec![0u8; stride];
        let mut cells = [[super::SURFACE; 10]; 10];
        let mut out = 0;
        let widest = width.max(height);
        let w = (width * 10 / widest).max(1);
        let h = (height * 10 / widest).max(1);
        for y in 0..height {
            let mut filter = [0u8];
            decoder.read_exact(&mut filter).ok()?;
            decoder.read_exact(&mut row).ok()?;
            if filter[0] != 0 {
                for i in 0..stride {
                    let left = if i >= channels { row[i - channels] } else { 0 };
                    let up = prev[i];
                    let origin = if i >= channels { prev[i - channels] } else { 0 };
                    let prediction = match filter[0] {
                        1 => left,
                        2 => up,
                        3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                        4 => paeth(left, up, origin),
                        _ => return None,
                    };
                    row[i] = row[i].wrapping_add(prediction);
                }
            }
            while out < h && (2 * out + 1) * height / (2 * h) == y {
                for x in 0..w {
                    let i = (2 * x + 1) * width / (2 * w) * channels;
                    let a = if channels == 4 {
                        u32::from(row[i + 3])
                    } else {
                        255
                    };
                    let over = |v: u8| ((u32::from(v) * a + 31 * (255 - a)) / 255) as u8;
                    cells[out + (10 - h) / 2][x + (10 - w) / 2] =
                        crate::theme::home::pixel(over(row[i]), over(row[i + 1]), over(row[i + 2]));
                }
                out += 1;
            }
            std::mem::swap(&mut prev, &mut row);
        }
        if decoder.read(&mut [0]).ok()? != 0 || decoder.total_in() != compressed.len() as u64 {
            return None;
        }
        Some(Self {
            width,
            height,
            cells,
        })
    }
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let da = (p - i16::from(a)).abs();
    let db = (p - i16::from(b)).abs();
    let dc = (p - i16::from(c)).abs();
    if da <= db && da <= dc {
        a
    } else if db <= dc {
        b
    } else {
        c
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn png(width: u32, pixels: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut append = |name: &[u8; 4], data: &[u8]| {
            let mut crc = flate2::Crc::new();
            crc.update(name);
            crc.update(data);
            bytes.extend((data.len() as u32).to_be_bytes());
            bytes.extend(name);
            bytes.extend(data);
            bytes.extend(crc.sum().to_be_bytes());
        };
        let mut header = width.to_be_bytes().to_vec();
        header.extend([0, 0, 0, 1, 8, 6, 0, 0, 0]);
        append(b"IHDR", &header);
        let mut zip = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        zip.write_all(pixels).unwrap();
        append(b"IDAT", &zip.finish().unwrap());
        append(b"IEND", &[]);
        bytes
    }

    #[test]
    fn preview_is_local_and_send_rechecks_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let root = Some(dir.path());
        let path = dir.path().join("Order image.png");
        fs::write(&path, png(1, &[0, 200, 80, 120, 255])).unwrap();
        let file = stage(root, "Order image.png").unwrap();
        assert!(file.label().contains("PNG · 1×1"));
        let area = Rect::new(4, 2, 40, 4);
        let mut buf = Buffer::empty(area);
        file.draw(&mut buf, area);
        assert_eq!(buf[(4, 2)].fg, crate::theme::home::pixel(200, 80, 120));
        assert!(file.prompt(root, "/kill").is_err());
        assert!(file.prompt(root, ":sage").is_err());
        let prompt = file.prompt(root, "Inspect").unwrap();
        assert!(prompt.starts_with("Inspect\n\nAttached project files"));
        assert!(prompt.contains("Order image.png"));
        assert!(file.prompt(None, "").is_err());
        fs::write(&path, png(1, &[0, 200, 80, 119, 255])).unwrap();
        assert!(file.prompt(root, "Inspect").is_err());
    }

    #[test]
    fn invalid_or_oversized_raster_has_no_thumbnail() {
        for filter in 0..=4 {
            assert!(Thumbnail::png(&png(1, &[filter, 41, 42, 43, 255])).is_some())
        }
        for width in [0, 8193, u32::MAX] {
            assert!(Thumbnail::png(&png(width, &[])).is_none())
        }
        let image = png(1, &[0, 0, 121, 33, 255]);
        for n in 0..image.len() {
            assert!(Thumbnail::png(&image[..n]).is_none())
        }
        assert!(Thumbnail::png(&png(1, &[5, 1, 2, 3, 4])).is_none());
        assert!(Thumbnail::png(&png(1, &[0, 0, 1, 2, 3, 4])).is_none());
    }

    #[test]
    fn rejects_escapes_controls_links_and_large_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = Some(dir.path());
        for value in [
            ".env",
            "dir/../file.txt",
            "bad\nname",
            "bad\u{202e}name",
            "",
        ] {
            assert!(stage(root, value).is_err())
        }
        let path = dir.path().join("regular.txt");
        fs::write(&path, "hello").unwrap();
        let file = stage(root, "regular.txt").unwrap();
        assert!(file.preview.is_none());
        assert!(file.prompt(root, "").unwrap().contains("regular.txt"));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, dir.path().join("alias")).unwrap();
            assert!(stage(root, "alias").is_err());
            fs::hard_link(&path, dir.path().join("copy")).unwrap();
            assert!(stage(root, "copy").is_err());
            assert!(file.prompt(root, "Inspect").is_err());
        }
        fs::File::create(dir.path().join("huge"))
            .unwrap()
            .set_len(LIMIT + 1)
            .unwrap();
        assert!(stage(root, "huge").is_err());
    }
}

fn safe_path(path: &str) -> bool {
    path.len() <= 512
        && path.split('/').all(|n| {
            !n.is_empty()
                && !n.starts_with(['.', ' '])
                && !n.ends_with(['.', ' '])
                && n.chars()
                    .all(|c| c.is_alphanumeric() || "-_. ()@+".contains(c))
        })
}

// Suggestions are names only. Selection always goes through stage and snapshot.
pub(super) fn suggestions(root: &Path) -> Option<Vec<String>> {
    let root = root.canonicalize().ok()?;
    root.parent()?;
    let dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).ok()?;
    let mut files: Vec<_> = dir
        .entries()
        .ok()?
        .take(256)
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            (safe_path(&name) && entry.file_type().ok()?.is_file()).then_some(name)
        })
        .collect();
    files.sort();
    Some(files)
}
