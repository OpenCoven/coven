//! A bounded per-project shelf. Only explicitly saved documents reach disk.
//! No daemon records, generated actions, chat state or model prompts belong here.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX: usize = 12;
const LIMIT: u64 = 1024 * 1024;
const INVALID: &str = "Invalid page library · file left unchanged";
const UNAVAILABLE: &str = "Cannot save · check project and private home";
const STALE: &str = "Library changed elsewhere · reopen Coven before saving";
const FULL: &str = "Page limit reached · remove a page first";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    version: u8,
    project: String,
    pages: Vec<Document>,
}

#[derive(Default)]
pub(super) struct Shelf {
    file: Option<PathBuf>,
    project: String,
    fingerprint: Option<blake3::Hash>,
    saved: HashSet<Uuid>,
    pub docs: Vec<Document>,
    pub cursor: Option<usize>,
    pub error: Option<&'static str>,
    dirty: bool,
}

impl Document {
    fn valid(&self) -> bool {
        self.page.validate().is_ok()
            && !self.id.is_nil()
            && self.checked.len() == self.page.rows.len()
            && self.index < self.checked.len()
            && self
                .page
                .rows
                .iter()
                .zip(&self.checked)
                .all(|(r, c)| !*c || matches!(r.kind, Kind::Group | Kind::Task))
            && (!self.imported || self.source.is_none())
            && self.checklist.as_ref().is_none_or(|key| {
                self.imported
                    && key.valid()
                    && self
                        .origin
                        .as_ref()
                        .is_none_or(|t| t.scope.session == key.session)
            })
            && self.origin.as_ref().is_none_or(|t| {
                let segment = |id: &str| {
                    !id.is_empty()
                        && id.len() <= 128
                        && id
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                };
                self.imported
                    && segment(&t.scope.session)
                    && segment(&t.event)
                    && t.seq > 0
                    && segment(&t.scope.harness)
                    && t.receipt.as_deref().is_none_or(segment)
                    && t.scope.conversation.as_deref().is_none_or(segment)
            })
            && self.source.as_ref().is_none_or(|s| s.excerpt.valid())
    }

    // Local model rows have positional IDs. Carry a check only when its meaning
    // is unchanged and unambiguous, even if the model reorders the page.
    fn revised(&self, page: Page) -> Self {
        let mut next = Self {
            page,
            ..self.clone()
        };
        next.checked = vec![false; next.page.rows.len()];
        next.index = 0;
        next.scroll = 0;
        for i in 0..next.page.rows.len() {
            let row = &next.page.rows[i];
            let same =
                |r: &Row| r.kind == row.kind && r.label == row.label && r.detail == row.detail;
            let mut matches = self.page.rows.iter().enumerate().filter(|(_, r)| same(r));
            if let Some((j, old)) = matches.next().filter(|_| {
                matches.next().is_none() && next.page.rows.iter().filter(|r| same(r)).count() == 1
            }) {
                next.page.rows[i].id = old.id.clone();
                next.checked[i] = self.checked[j];
                if self.index == j {
                    next.index = i;
                    next.scroll = self.scroll;
                }
            } else {
                next.page.rows[i].id = Uuid::new_v4().to_string();
            }
        }
        next
    }
}

fn read(path: &Path) -> Result<Option<Vec<u8>>, &'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(UNAVAILABLE),
    };
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(INVALID);
    }
    let mut bytes = vec![];
    fs::File::open(path)
        .and_then(|f| f.take(LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() as u64 > LIMIT {
        return Err(INVALID);
    }
    Ok(Some(bytes))
}

impl Shelf {
    pub fn load(home: Option<&Path>, root: Option<&Path>) -> Self {
        let (Some(home), Some(root)) = (home, root.and_then(|r| r.canonicalize().ok())) else {
            return Self::default();
        };
        let project = blake3::hash(root.as_os_str().as_encoded_bytes())
            .to_hex()
            .to_string();
        let file = home.join(format!("terminal-pages-{project}.json"));
        let mut shelf = Self {
            project,
            file: Some(file.clone()),
            ..Default::default()
        };
        if let Err(e) = shelf.restore(&file) {
            shelf.error = Some(e);
        }
        shelf
    }
    fn restore(&mut self, path: &Path) -> Result<(), &'static str> {
        let Some(bytes) = read(path)? else {
            return Ok(());
        };
        let data: Stored = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        let mut ids = HashSet::new();
        if data.version != 1
            || data.project != self.project
            || data.pages.len() > MAX
            || !data.pages.iter().all(|d| d.valid() && ids.insert(d.id))
        {
            return Err(INVALID);
        }
        self.fingerprint = Some(blake3::hash(&bytes));
        self.docs = data.pages;
        self.saved = ids;
        Ok(())
    }
    pub fn saved(&self, id: Uuid) -> bool {
        self.saved.contains(&id)
    }
    fn sync(&mut self, doc: &Document) {
        if let Some(old) = self.docs.iter_mut().find(|d| d.id == doc.id) {
            if old != doc {
                self.dirty |= self.saved.contains(&doc.id);
                old.clone_from(doc);
            }
        }
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(e) = self.error {
            return Err(e);
        }
        let path = self.file.as_ref().ok_or(UNAVAILABLE)?;
        let home = path.parent().ok_or(UNAVAILABLE)?;
        let pages: Vec<_> = self
            .docs
            .iter()
            .filter(|d| self.saved(d.id))
            .cloned()
            .collect();
        if pages.len() > MAX || !pages.iter().all(Document::valid) {
            return Err(INVALID);
        }
        if !home.is_dir() {
            crate::durable_fs::create_dir_all(home).map_err(|_| UNAVAILABLE)?;
        }
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(home.join("terminal-pages.lock"))
            .map_err(|_| UNAVAILABLE)?;
        lock.try_lock().map_err(|_| "Library busy · P retries")?;
        if read(path)?.as_deref().map(blake3::hash) != self.fingerprint {
            return Err(STALE);
        }
        if pages.is_empty() {
            if self.fingerprint.is_some() {
                fs::remove_file(path).map_err(|_| UNAVAILABLE)?;
            }
            self.fingerprint = None;
        } else {
            let bytes = serde_json::to_vec(&Stored {
                version: 1,
                project: self.project.clone(),
                pages,
            })
            .map_err(|_| INVALID)?;
            if bytes.len() as u64 > LIMIT {
                return Err(FULL);
            }
            let mut file = tempfile::NamedTempFile::new_in(home).map_err(|_| UNAVAILABLE)?;
            file.write_all(&bytes)
                .and_then(|()| file.as_file().sync_all())
                .map_err(|_| UNAVAILABLE)?;
            file.persist(path).map_err(|_| UNAVAILABLE)?;
            self.fingerprint = Some(blake3::hash(&bytes));
        }
        self.dirty = false;
        Ok(())
    }
    fn persist(&mut self, id: Uuid, keep: bool) -> Result<(), &'static str> {
        let old = self.saved.clone();
        if keep {
            if self.saved.len() >= MAX && !self.saved(id) {
                return Err(FULL);
            }
            self.saved.insert(id);
        } else {
            self.saved.remove(&id);
        }
        let dirty = self.dirty;
        self.dirty = true;
        if let Err(e) = self.flush() {
            self.saved = old;
            self.dirty = dirty;
            return Err(e);
        }
        Ok(())
    }
}

impl Browser {
    pub(super) fn capture_cursor(&mut self) {
        if self.tab() == Tab::Page && self.review.is_none() && self.shelf.cursor.is_none() {
            if let Some(doc) = &mut self.state.generated {
                doc.index = self.state.pos.index;
                doc.scroll = self.scroll;
            }
        }
    }
    pub(super) fn stash(&mut self) {
        if let Some(doc) = &self.state.generated {
            self.shelf.sync(doc);
        }
    }
    pub(super) fn flush_pages(&mut self) {
        self.stash();
        if let Err(e) = self.shelf.flush() {
            self.notice = e.into();
        }
    }
    pub(super) fn accept(&mut self, mut doc: Document, edit: bool, msg: &str) {
        if edit {
            let Some(old) = &self.state.generated else {
                return;
            };
            doc = old.revised(doc.page);
            if let Some(s) = &mut doc.source {
                s.offline = false;
            }
        } else if self.shelf.docs.len() >= MAX * 2 {
            self.notice = FULL.into();
            return;
        }
        if !doc.valid() {
            self.notice = INVALID.into();
            return;
        }
        self.stash();
        self.checkpoint();
        if edit {
            self.shelf.sync(&doc);
        } else {
            self.shelf.docs.push(doc.clone());
        }
        self.open_doc(doc);
        self.notice = msg.into();
        self.flush_pages();
    }
    fn open_doc(&mut self, doc: Document) {
        let pos = Location {
            tab: Tab::Page,
            page: Some(doc.id),
            index: doc.index,
            ..Location::default()
        };
        let scroll = doc.scroll;
        self.state.generated = Some(doc);
        self.shelf.cursor = None;
        self.visit(pos);
        self.scroll = scroll;
    }
    pub(super) fn open_index(&mut self, i: usize) {
        self.stash();
        if let Some(doc) = self.shelf.docs.get(i).cloned() {
            self.open_doc(doc);
            self.notice.clear();
        }
    }
    pub(super) fn save_page(&mut self) {
        self.stash();
        if let Some(d) = &self.state.generated {
            self.notice = match self.shelf.persist(d.id, true) {
                Ok(()) => "Saved privately · L Pages · M Rename · Delete Forget",
                Err(e) => e,
            }
            .into();
        }
    }
    pub(super) fn rename_page(&mut self, title: &str) {
        if let Some(d) = &self.state.generated {
            let mut doc = d.clone();
            doc.page.title = title.into();
            if !doc.valid() {
                self.notice = "Use 1–72 printable characters".into();
                return;
            }
            self.checkpoint();
            self.state.generated = Some(doc);
            self.notice = "Renamed".into();
            self.flush_pages();
        }
    }
    pub(super) fn forget_page(&mut self, confirm: &str) {
        if confirm != "forget" {
            self.notice = "Kept this page".into();
            return;
        }
        let Some(id) = self.state.generated.as_ref().map(|d| d.id) else {
            return;
        };
        if self.shelf.saved(id) {
            if let Err(e) = self.shelf.persist(id, false) {
                self.notice = e.into();
                return;
            }
        }
        self.shelf.docs.retain(|d| d.id != id);
        self.back.retain(|p| p.page != Some(id));
        self.forward.retain(|p| p.page != Some(id));
        self.marks.retain(|p| p.page != Some(id));
        self.undo.clear();
        self.state.generated = None;
        self.state.pos = Location {
            tab: Tab::Page,
            ..Location::default()
        };
        self.focus_detail = false;
        self.scroll = 0;
        self.hunk = 0;
        self.shelf.cursor = (!self.shelf.docs.is_empty()).then_some(0);
        self.notice = "Page removed · GitHub history is separate".into();
    }
    fn active_index(&self) -> Option<usize> {
        let id = self.state.generated.as_ref()?.id;
        self.shelf.docs.iter().position(|d| d.id == id)
    }
    pub(super) fn page_key(&mut self, key: K) -> bool {
        if let Some(i) = self.shelf.cursor {
            self.notice.clear();
            let end = self.shelf.docs.len().saturating_sub(1);
            match key {
                K::Esc | K::Char('l' | 'b') => self.shelf.cursor = None,
                K::Enter | K::Char(' ') => self.open_index(i),
                K::Up | K::Char('k') => self.shelf.cursor = Some(i.saturating_sub(1)),
                K::Down | K::Char('j') => self.shelf.cursor = Some((i + 1).min(end)),
                K::Home => self.shelf.cursor = Some(0),
                K::End => self.shelf.cursor = Some(end),
                _ => {
                    self.shelf.cursor = None;
                    return false;
                }
            }
            return true;
        }
        if key == K::Char('l') && self.tab() != Tab::Docs
            || key == K::Char('b') && self.tab() == Tab::Page
        {
            self.stash();
            if self.tab() != Tab::Page {
                self.go(Tab::Page);
            }
            self.shelf.cursor = Some(self.active_index().unwrap_or(0));
            self.notice.clear();
            return true;
        }
        if self.tab() != Tab::Page {
            return false;
        }
        match key {
            K::Char('p') => self.save_page(),
            K::Char('m') if self.state.generated.is_some() => self.start(Mode::Rename),
            K::Delete | K::Char('z') if self.state.generated.is_some() => self.start(Mode::Forget),
            K::Char('[' | ']') if !self.shelf.docs.is_empty() => {
                if self.hunk_key(key) {
                    return true;
                }
                let len = self.shelf.docs.len();
                let next = self.active_index().map_or(0, |i| {
                    (i + if key == K::Char(']') { 1 } else { len - 1 }) % len
                });
                self.open_index(next);
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(b: &mut Browser, k: K) {
        b.event(Event::Key(crossterm::event::KeyEvent::from(k)))
    }
    fn input(b: &mut Browser, text: &str) {
        b.event(Event::Paste(text.into()));
        key(b, K::Enter)
    }
    #[test]
    fn opt_in_private_restart_position_revision_and_forget() {
        let home = tempfile::tempdir().unwrap();
        let root = tempfile::tempdir().unwrap();
        let new = || Browser::for_home(Some(home.path()), Some(root.path()));
        let mut b = new();
        b.import_reply(Some("# First\n- [ ] A\n- [ ] B"));
        let path = b.shelf.file.clone().unwrap();
        assert!(!path.exists());
        key(&mut b, K::Char('p'));
        key(&mut b, K::Char('m'));
        input(&mut b, "Study 雪");
        key(&mut b, K::Down);
        key(&mut b, K::Enter);
        key(&mut b, K::Char('>'));
        key(&mut b, K::Char('6'));
        b.import_reply(Some("# Extra\n- [ ] C"));
        b.save_positions();
        assert!(!fs::read_to_string(&path).unwrap().contains("Extra"));
        key(&mut b, K::Char('['));
        assert_eq!(b.state.pos.index, 1);
        assert_eq!(b.scroll, 2);
        key(&mut b, K::Right);
        key(&mut b, K::Left);
        assert_eq!(b.state.generated.as_ref().unwrap().page.title, "Extra");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        }
        assert!(Shelf::load(Some(home.path()), Some(home.path()))
            .docs
            .is_empty());
        let mut b = new();
        key(&mut b, K::Char('l'));
        key(&mut b, K::Enter);
        assert_eq!(b.state.pos.index, 1);
        assert_eq!(b.scroll, 2);
        let d = b.state.generated.as_ref().unwrap();
        assert_eq!(d.page.title, "Study 雪");
        assert_eq!(d.checked, [false, true]);
        key(&mut b, K::Delete);
        input(&mut b, "no");
        assert!(path.exists());
        key(&mut b, K::Delete);
        input(&mut b, "forget");
        assert!(!path.exists());
        key(&mut b, K::Char('u'));
        assert!(b.state.generated.is_none() && new().shelf.docs.is_empty());
    }
    #[test]
    fn moving_a_task_retains_identity_but_changed_or_ambiguous_tasks_reset() {
        let page = |s| coven_workspace::page::from_reply(s).unwrap();
        let mut doc = Document::new(page("- [ ] A\n- [ ] B"));
        doc.checked[0] = true;
        let next = doc.revised(page("- [ ] B\n- [ ] A"));
        assert!(next.valid());
        assert_eq!(next.index, 1);
        assert_eq!(next.page.rows[1].id, doc.page.rows[0].id);
        assert_eq!(next.checked, [false, true]);
        for s in [
            "- [ ] A: new detail\n- [ ] B",
            "- [ ] A\n- [ ] A",
            "- A\n- [ ] B",
        ] {
            let new = doc.revised(page(s));
            assert!(new.valid());
            assert_eq!(new.checked, [false, false]);
        }
    }
    #[test]
    fn stale_and_malformed_files_do_not_overwrite_the_newer_library() {
        let home = tempfile::tempdir().unwrap();
        let browser = || Browser::for_home(Some(home.path()), Some(home.path()));
        let mut b = browser();
        let mut other = browser();
        b.import_reply(Some("- [ ] real"));
        b.save_page();
        other.import_reply(Some("- [ ] stale"));
        other.save_page();
        assert_eq!(other.notice, STALE);
        assert_eq!(browser().shelf.docs[0].page.rows[0].label, "real");
        let path = b.shelf.file.unwrap();
        let original: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        for (key, val) in [
            ("version", serde_json::json!(10)),
            ("project", serde_json::json!("elsewhere")),
            (
                "pages",
                serde_json::json!([original["pages"][0], original["pages"][0]]),
            ),
        ] {
            let mut data = original.clone();
            data[key] = val;
            let bytes = serde_json::to_vec(&data).unwrap();
            fs::write(&path, &bytes).unwrap();
            let mut invalid = browser();
            assert!(invalid.shelf.docs.is_empty());
            invalid.import_reply(Some("- [ ] local"));
            invalid.save_page();
            assert_eq!(invalid.notice, INVALID);
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::write(path, vec![b' '; LIMIT as usize + 1]).unwrap();
        assert_eq!(browser().shelf.error, Some(INVALID));
    }
}
