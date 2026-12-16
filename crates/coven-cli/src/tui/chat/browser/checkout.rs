//! User-initiated comparison against this terminal's project. Never open a
//! session's projectRoot as a capability or start a git process in the repo.
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};

use std::{
    io::Read,
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
};

use super::{
    edits::{self, Edit},
    Browser, Tab, K,
};
use crate::tui::chat::client::{ChatClient, DaemonChatClient};

const MAX_BYTES: u64 = 512 * 1024;
const READ_ERROR: &str = "Source unavailable · check project, file type and permissions";
pub(super) struct Source {
    pub path: String,
    pub lines: Vec<String>,
    pub cursor: usize,
    pub comparison: &'static str,
    pub matches: bool,
    pub targets: Vec<usize>,
    pub hunk: usize,
    pub horizontal: usize,
}
type Answer = Result<Source, &'static str>;
#[derive(Default)]
pub(super) struct View {
    pub source: Option<Source>,
    pub pending: Option<Receiver<Answer>>,
}

fn reparse(m: &cap_std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        m.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        let _ = m;
        false
    }
}

fn read(root: &Path, path: &str) -> Option<String> {
    if !edits::relative(path)
        || root.parent().is_none()
        || crate::project::canonical_project_root(root).ok()? != root
    {
        return None;
    }
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).ok()?;
    let device = dir.dir_metadata().ok()?.dev();
    let mut names = path.split('/');
    let name = names.next_back()?;
    for part in names {
        dir = dir.open_dir_nofollow(part).ok()?;
        let meta = dir.dir_metadata().ok()?;
        if !meta.is_dir() || reparse(&meta) || meta.dev() != device {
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
    let file = dir.open_with(name, &options).ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file()
        || reparse(&info)
        || info.dev() != device
        || info.nlink() != 1
        || info.len() > MAX_BYTES
    {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 == info.len() && !text.contains('\0')).then_some(text)
}

impl Source {
    fn from_text(
        path: String,
        patch: &str,
        edit: Option<&Edit>,
        text: String,
        hunk: usize,
    ) -> Self {
        // Git's SHA-1 is used only to compare bytes, never for authority.
        let actual = edits::blob(&text);
        let (matches, comparison) = match edit {
            Some(edit) if edit.after.as_deref() == Some(&actual) => {
                (true, "Bytes match reported Git blob")
            }
            Some(edit) if edit.after.is_some() => (false, "Different from reported Git blob"),
            _ => (false, "Local snapshot · no blob comparison"),
        };
        let lines: Vec<_> = text
            .lines()
            .map(|line| super::session::text(&line.replace('\t', "    "), 4096))
            .collect();
        let targets = patch
            .lines()
            .filter_map(edits::hunk_line)
            .map(|line| line.saturating_sub(1).min(lines.len().saturating_sub(1)))
            .collect::<Vec<_>>();
        let hunk = hunk.saturating_sub(1).min(targets.len().saturating_sub(1));
        let cursor = targets.get(hunk).copied().unwrap_or_default();
        Self {
            path,
            lines,
            cursor,
            comparison,
            matches,
            targets,
            hunk,
            horizontal: 0,
        }
    }
    fn move_to(&mut self, offset: isize) {
        self.cursor = self
            .cursor
            .saturating_add_signed(offset)
            .min(self.lines.len().saturating_sub(1));
    }
    pub fn key(&mut self, key: K) {
        match key {
            K::Char('j' | '>') | K::Down => self.move_to(1),
            K::Char('k' | '<') | K::Up => self.move_to(-1),
            K::PageDown => self.move_to(10),
            K::PageUp => self.move_to(-10),
            K::Home => self.cursor = 0,
            K::End => self.cursor = self.lines.len().saturating_sub(1),
            K::Right => {
                self.horizontal = (self.horizontal + 8).min(
                    self.lines
                        .get(self.cursor)
                        .map_or(0, |l| l.chars().count().saturating_sub(1)),
                )
            }
            K::Left => self.horizontal = self.horizontal.saturating_sub(8),
            K::Char(c @ ('[' | ']')) if !self.targets.is_empty() => {
                let len = self.targets.len();
                self.hunk = (self.hunk + if c == ']' { 1 } else { len - 1 }) % len;
                self.cursor = self.targets[self.hunk];
                self.horizontal = 0;
            }
            _ => {}
        }
    }
}

impl Browser {
    pub(super) fn current_edit(&self) -> Option<&Edit> {
        if self.tab() != Tab::Changes {
            return None;
        }
        let row = self.session_rows().get(self.state.pos.index)?;
        self.panel
            .data
            .as_ref()?
            .edits
            .iter()
            .find(|e| e.key() == row.id)
    }

    pub(super) fn open_checkout(&mut self) {
        let Some(data) = &self.panel.data else {
            return;
        };
        let (path, patch, line) = if let Some(run) = self.current_run() {
            let Some((path, n)) = run.location.clone() else {
                self.notice = "No supported source location in this report".into();
                return;
            };
            (path, String::new(), Some(n))
        } else {
            let Some(row) = data.pages[1].get(self.state.pos.index) else {
                return;
            };
            let Some((_, path)) = row.id.split_once("/diff/") else {
                self.notice = "Select a file to compare".into();
                return;
            };
            (
                path.strip_prefix('/').unwrap_or(path).to_string(),
                row.detail.clone(),
                None,
            )
        };
        let (Some(home), Some(root)) = (self.panel.home.clone(), self.panel.root.clone()) else {
            return;
        };
        if Path::new(&data.session.project_root) != root || !edits::relative(&path) {
            self.notice = "Source outside this project or unsupported path".into();
            return;
        }
        let slot = match super::session::ReadSlot::reserve() {
            Ok(slot) => slot,
            Err(e) => {
                self.notice = e.into();
                return;
            }
        };
        let session = data.session.clone();
        let edit = self.current_edit().cloned();
        let hunk = self.hunk;
        let (tx, rx) = std::sync::mpsc::channel();
        self.checkout.pending = Some(rx);
        self.notice.clear();
        std::thread::spawn(move || {
            let request = || -> Answer {
                let mut client = DaemonChatClient::with_coven_home(home);
                let current = client.get_session(&session.id).map_err(|_| READ_ERROR)?;
                if !super::session::same_session(&session, &current) {
                    return Err(READ_ERROR);
                }
                let text = read(&root, &path).ok_or(READ_ERROR)?;
                let mut view = Source::from_text(path, &patch, edit.as_ref(), text, hunk);
                if let Some(n) = line {
                    if n > view.lines.len() {
                        return Err("Reported line no longer exists in this checkout");
                    }
                    view.cursor = n - 1;
                    view.comparison = "Local snapshot · reported location";
                }
                Ok(view)
            };
            let result = request();
            drop(slot);
            let _ = tx.send(result);
        });
    }

    pub(super) fn poll_checkout(&mut self) -> bool {
        let Some(rx) = &self.checkout.pending else {
            return false;
        };
        match rx.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Ok(Ok(view)) => self.checkout.source = Some(view),
            Ok(Err(msg)) => self.notice = msg.into(),
            Err(_) => self.notice = READ_ERROR.into(),
        }
        self.checkout.pending = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_is_local_bounded_text_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::project::canonical_project_root(dir.path()).unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        let file = root.join("src/file");
        std::fs::write(&file, "sample\n").unwrap();
        assert_eq!(read(&root, "src/file").unwrap(), "sample\n");
        for name in [
            "/file",
            "src/../file",
            "src\\file",
            ".config",
            "src//file",
            "src/.env",
            "src",
        ] {
            assert_eq!(read(&root, name), None, "{name}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("src", root.join("alias")).unwrap();
            std::os::unix::fs::symlink("src/file", root.join("link")).unwrap();
            assert!(read(&root, "alias/file").is_none());
            assert!(read(&root, "link").is_none());
        }
        std::fs::write(&file, b"data\0").unwrap();
        assert!(read(&root, "src/file").is_none());
        std::fs::write(&file, vec![b'a'; MAX_BYTES as usize + 1]).unwrap();
        assert!(read(&root, "src/file").is_none());
        std::fs::write(&file, "sample").unwrap();
        std::fs::hard_link(&file, root.join("copy")).unwrap();
        assert!(read(&root, "src/file").is_none());
    }
    #[test]
    fn local_source_uses_after_lines_and_reports_drift() {
        let f = Edit {
            path: "file".into(),
            event: "e".into(),
            seq: 2,
            patch: "@@ -1 +1 @@\n@@ -3 +4,2 @@".into(),
            after: Some(edits::blob("a\nb\nc\nd\n")),
        };
        let s = Source::from_text(f.path.clone(), &f.patch, Some(&f), "a\nb\nc\nd\n".into(), 2);
        assert!(s.matches);
        assert_eq!(s.cursor, 3);
        let mut other = Source::from_text(f.path.clone(), &f.patch, Some(&f), "other\n".into(), 2);
        assert!(!other.matches);
        assert_eq!(other.cursor, 0);
        other.key(K::Char(']'));
        assert_eq!(other.cursor, 0);
    }
}
