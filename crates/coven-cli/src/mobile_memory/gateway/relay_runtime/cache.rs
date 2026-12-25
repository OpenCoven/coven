//! One bounded scheduling snapshot per manager, never an admission cache.
use super::*;
use crate::mobile_memory::config::{validate_private_directory, validate_private_file_metadata};
use std::{fs, io, path::Path, time::SystemTime};

#[derive(PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

#[cfg(test)]
type Inspected = Box<dyn FnMut(&Path)>;
#[cfg(test)]
thread_local! {
    /// Runs after a watched file's metadata is read and before it is checked.
    pub(super) static INSPECTED: std::cell::RefCell<Option<Inspected>> =
        const { std::cell::RefCell::new(None) };
}

fn stamps(home: &Path, names: &[impl AsRef<str>]) -> Result<Vec<Option<Stamp>>> {
    let directory = home.join("mobile");
    validate_private_directory(&directory)?;
    names
        .iter()
        .map(|name| {
            let path = directory.join(name.as_ref());
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
            #[cfg(test)]
            INSPECTED.with_borrow_mut(|inspected| {
                if let Some(inspected) = inspected {
                    inspected(&path);
                }
            });
            // Check the metadata that becomes the stamp. Looking the path up
            // again would report a file deleted in between as unsafe, and every
            // enrollment deletes its journal.
            validate_private_file_metadata(&path, &metadata)?;
            Ok(Some(Stamp {
                length: metadata.len(),
                modified: metadata.modified()?,
                created: metadata.created().ok(),
                #[cfg(unix)]
                identity: {
                    use std::os::unix::fs::MetadataExt;
                    (
                        metadata.dev(),
                        metadata.ino(),
                        metadata.ctime(),
                        metadata.ctime_nsec(),
                    )
                },
            }))
        })
        .collect()
}

pub(super) struct Cache<T> {
    stamp: Option<Vec<Option<Stamp>>>,
    pub(super) value: Option<T>,
    /// What this refresh read when a watched file changed before the read could
    /// be stamped. The read itself succeeded, so it is evidence about this pass
    /// only: it is never cached, and the next refresh always reads again.
    pub(super) raced: Option<T>,
    failures: usize,
    retry_after: Option<Instant>,
    /// Runs between the read and its second stamp, where a writer can race it.
    #[cfg(test)]
    pub(super) after_load: Option<Box<dyn FnMut() + Send + Sync>>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            stamp: None,
            value: None,
            raced: None,
            failures: 0,
            retry_after: None,
            #[cfg(test)]
            after_load: None,
        }
    }
}

impl<T> Cache<T> {
    pub(super) fn refresh(
        &mut self,
        home: &Path,
        names: &[impl AsRef<str>],
        force: bool,
        now: Instant,
        load: impl FnOnce() -> Result<T>,
    ) {
        self.raced = None;
        let Ok(before) = stamps(home, names) else {
            self.stamp = None;
            self.value = None;
            return;
        };
        if !force
            && self.stamp.as_ref() == Some(&before)
            && (self.value.is_some() || self.retry_after.is_some_and(|after| now < after))
        {
            return;
        }
        self.value = load().ok();
        #[cfg(test)]
        if let Some(after_load) = &mut self.after_load {
            after_load();
        }
        // Never label a raced read with the newer file's stamp. Discard the
        // snapshot and try on the next tick; no unbounded read/retry loop.
        let after = stamps(home, names).ok();
        if after.as_ref() == Some(&before) {
            self.stamp = Some(before);
            if self.value.is_some() {
                self.failures = 0;
                self.retry_after = None;
            } else {
                // Lock/I/O failures can recover without changing any watched file.
                // Keep failed snapshots closed, but retry them at a bounded rate.
                self.failures = self.failures.saturating_add(1);
                self.retry_after = Some(now + retry_delay(self.failures));
            }
        } else {
            // Report a raced read apart from a failed one. Files that can no
            // longer be inspected are a failure, whatever the read returned.
            let read = self.value.take();
            self.raced = after.and(read);
            self.stamp = None;
        }
    }

    /// The value the current pass may act on: the stamped snapshot, or the read
    /// it just made if a writer raced the stamp.
    pub(super) fn observed(&self) -> Option<&T> {
        self.value.as_ref().or(self.raced.as_ref())
    }
}

/// All durable inputs used by v2 load/check_channel, including legacy protocol
/// floors and restore fences that can change without rewriting devices.json.
pub(super) fn channel_files(id: Uuid) -> Vec<String> {
    let mut files: Vec<_> = super::super::super::registry::SCHEDULING_FILES
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    files.extend([
        "host-key.pem".to_owned(),
        "host-identity.json".to_owned(),
        ".transport-restore.required".to_owned(),
        "transport-restore.json".to_owned(),
        format!("transport-{id}.json"),
        format!(".transport-v2-{id}.required"),
    ]);
    files
}
