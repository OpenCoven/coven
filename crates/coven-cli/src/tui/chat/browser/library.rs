//! Local navigation metadata only. No page bodies, model output or credentials.
use super::*;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

const RECENT: usize = 12;
const SAVED: usize = 20;
const POSITIONS: usize = 40;
const LIMIT: u64 = 192 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Location {
    pub url: String,
    pub index: usize,
}

impl Location {
    pub fn new(url: &str, index: usize) -> Self {
        Self {
            url: url.into(),
            index,
        }
    }
    pub fn path(&self) -> &str {
        self.url
            .strip_prefix("https://github.com/")
            .unwrap_or(&self.url)
    }
    fn root(&self) -> (&str, &str) {
        let mut parts = self.path().split('/');
        (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        )
    }
    fn valid(&self) -> bool {
        self.index < 4000
            && self.url.len() <= 2070
            && self
                .url
                .parse::<Project>()
                .is_ok_and(|p| p.url() == self.url)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Library {
    #[serde(skip)]
    file: Option<PathBuf>,
    #[serde(skip)]
    dirty: bool,
    pub saved: Vec<Location>,
    pub recent: Vec<Location>,
    positions: Vec<Location>,
}

impl Library {
    pub fn load(home: Option<&Path>) -> Self {
        let Some(home) = home else {
            return Self::default();
        };
        let path = home.join("github-reading.json");
        let read = || -> Option<Self> {
            let mut data = Vec::new();
            fs::File::open(&path)
                .ok()?
                .take(LIMIT + 1)
                .read_to_end(&mut data)
                .ok()?;
            if data.len() as u64 > LIMIT {
                return None;
            }
            let library: Self = serde_json::from_slice(&data).ok()?;
            (library.saved.len() <= SAVED
                && library.recent.len() <= RECENT
                && library.positions.len() <= POSITIONS
                && library
                    .saved
                    .iter()
                    .chain(&library.recent)
                    .chain(&library.positions)
                    .all(Location::valid))
            .then_some(library)
        };
        let mut result = read().unwrap_or_default();
        result.file = Some(path);
        result
    }
    pub fn flush(&mut self) -> std::io::Result<()> {
        let Some(path) = self.file.as_ref().filter(|_| self.dirty) else {
            return Ok(());
        };
        let home = path.parent().unwrap();
        if !home.is_dir() {
            crate::durable_fs::create_dir_all(home).map_err(std::io::Error::other)?;
        }
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        file.write_all(&serde_json::to_vec(self)?)?;
        file.persist(path)?;
        self.dirty = false;
        Ok(())
    }
    pub fn entries(&self) -> impl Iterator<Item = &Location> {
        self.saved.iter().chain(&self.recent)
    }
    pub fn position(&self, url: &str) -> Option<usize> {
        self.positions
            .iter()
            .find(|p| p.url == url)
            .map(|p| p.index)
    }
    pub fn record(&mut self, p: Location) {
        if self.recent.first() == Some(&p) || !p.valid() {
            return;
        }
        self.recent.retain(|prev| prev.root() != p.root());
        self.recent.insert(0, p.clone());
        self.recent.truncate(RECENT);
        self.positions.retain(|prev| prev.url != p.url);
        self.positions.insert(0, p);
        self.positions.truncate(POSITIONS);
        self.dirty = true;
    }
    pub fn toggle(&mut self, p: Location) -> &'static str {
        if !p.valid() {
            return "Cannot save this location";
        }
        self.dirty = true;
        if let Some(i) = self.saved.iter().position(|q| q == &p) {
            self.saved.remove(i);
            "Bookmark removed"
        } else {
            self.saved.insert(0, p);
            self.saved.truncate(SAVED);
            "Bookmarked · B library"
        }
    }
    pub fn remove(&mut self, index: usize) {
        if index < self.saved.len() {
            self.saved.remove(index);
        } else if index < self.entries().count() {
            let old = self.recent.remove(index - self.saved.len());
            self.positions.retain(|p| p.root() != old.root());
        }
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_positions_roundtrip_without_page_text() {
        let dir = tempfile::tempdir().unwrap();
        let mut l = Library::load(Some(dir.path()));
        for i in 0..80 {
            let p = Location::new(&format!("https://github.com/o/r{i}/blob/dev/src/a"), i);
            l.record(p.clone());
            l.toggle(p);
        }
        l.flush().unwrap();
        let mut l = Library::load(Some(dir.path()));
        assert_eq!(
            (l.saved.len(), l.recent.len(), l.positions.len()),
            (20, 12, 40)
        );
        assert_eq!(l.position(&l.saved[0].url), Some(79));
        let first = l.saved[0].clone();
        l.toggle(first.clone());
        l.remove(l.saved.len());
        assert_eq!(l.position(&first.url), None);
        l.flush().unwrap();
        let path = l.file.unwrap();
        let data = fs::read_to_string(&path)
            .unwrap()
            .replace("github.com", "other.test");
        fs::write(&path, data).unwrap();
        assert_eq!(Library::load(Some(dir.path())).entries().count(), 0);
        fs::write(&path, vec![b'x'; LIMIT as usize + 1]).unwrap();
        assert!(Library::load(Some(dir.path())).file.is_some());
    }
}
