//! One bounded scheduling snapshot per manager, never an admission cache.
use super::*;
use crate::mobile_memory::config::{validate_private_directory, validate_private_file};
use std::{fs, io, path::Path, time::SystemTime};

#[derive(PartialEq, Eq)]
struct Stamp {
    length: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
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
            validate_private_file(&path)?;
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
    pub(super) raced: bool,
    failures: usize,
    retry_after: Option<Instant>,
}

impl<T> Default for Cache<T> {
    fn default() -> Self {
        Self {
            stamp: None,
            value: None,
            raced: false,
            failures: 0,
            retry_after: None,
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
        self.raced = false;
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
        // Never label a raced read with the newer file's stamp. Discard the
        // snapshot and try on the next tick; no unbounded read/retry loop.
        if stamps(home, names).ok().as_ref() == Some(&before) {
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
            self.raced = true;
            self.stamp = None;
            self.value = None;
        }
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
