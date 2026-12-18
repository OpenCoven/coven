//! Coverage of a single authorized origin in an offline archival copy.
//! A matching legacy window cannot prove a read, a file revision, or permission
//! to use the text. No archived path is ever followed.
use std::path::Path;

/// Run the local owner's comparison. The same refusal covers all bad inputs.
pub fn compare(owner: &Path, copy: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        local::compare(owner, copy).ok()
    }
    #[cfg(not(unix))]
    {
        let _ = (owner, copy);
        None
    }
}

#[cfg(unix)]
mod local {
    use super::super::{chunk_text, hex_hash, CHUNK_OVERLAP, CHUNK_SIZE};
    use anyhow::{ensure, Result};
    use rusqlite::{limits::Limit, Connection, MAIN_DB};
    use rustix::{
        fs::{open, openat, statat, AtFlags, Mode, OFlags},
        io::Errno,
        process::{geteuid, getuid},
    };
    use serde::Deserialize;
    use serde_json::json;
    use std::{collections::BTreeMap, fs::File, io::Read, os::unix::fs::MetadataExt, path::Path};

    const MAX_COPY: usize = 16 << 20;
    const MAX_TEXT: usize = 64 << 10;
    const MAX_ROWS: i64 = 512;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Scope {
        owner_uid: u32,
        familiar: String,
        recorded_path: String,
        snapshot_sha256: String,
        current_sha256: String,
    }

    fn private_dir(path: &Path) -> Result<File> {
        let fd = File::from(open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let info = fd.metadata()?;
        ensure!(info.is_dir() && info.uid() == getuid().as_raw() && info.mode() & 0o077 == 0);
        Ok(fd)
    }

    fn read(dir: &File, name: &str, bound: usize) -> Result<Vec<u8>> {
        let file = File::from(openat(
            dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        let meta = file.metadata()?;
        ensure!(
            meta.is_file()
                && meta.uid() == getuid().as_raw()
                && meta.mode() & 0o077 == 0
                && meta.nlink() == 1
                && meta.len() <= bound as u64
        );
        let mut data = Vec::new();
        file.take(bound as u64 + 1).read_to_end(&mut data)?;
        ensure!(data.len() as u64 == meta.len());
        Ok(data)
    }

    pub(super) fn compare(owner: &Path, copy: &Path) -> Result<String> {
        ensure!(getuid() == geteuid());
        let owner = private_dir(owner)?;
        let scope: Scope = serde_json::from_slice(&read(&owner, "scope.json", 8192)?)?;
        ensure!(
            scope.owner_uid == getuid().as_raw()
                && (1..=64).contains(&scope.familiar.len())
                && scope
                    .familiar
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                && (1..=1024).contains(&scope.recorded_path.len())
                && !scope.recorded_path.chars().any(char::is_control)
                && scope.recorded_path.trim() == scope.recorded_path
        );
        let current = read(&owner, "current.txt", MAX_TEXT)?;
        ensure!(hex_hash(&current) == scope.current_sha256);
        let chunks = chunk_text(std::str::from_utf8(&current)?);
        ensure!(!chunks.is_empty());
        let image = image(&owner, copy, &scope.snapshot_sha256)?;
        inventory(&image, &scope, chunks)
    }

    fn image(owner: &File, copy: &Path, digest: &str) -> Result<Connection> {
        let copy = private_dir(copy)?;
        let a = owner.metadata()?;
        let b = copy.metadata()?;
        ensure!((a.dev(), a.ino()) != (b.dev(), b.ino()));
        for suffix in ["-wal", "-shm", "-journal"] {
            ensure!(matches!(
                statat(
                    &copy,
                    format!("snapshot.sqlite3{suffix}"),
                    AtFlags::SYMLINK_NOFOLLOW
                ),
                Err(Errno::NOENT)
            ));
        }
        let data = read(&copy, "snapshot.sqlite3", MAX_COPY)?;
        ensure!(hex_hash(&data) == digest);
        // Accept only a complete stand-alone rollback-journal image. Deserializing
        // the approved bytes avoids reopening a path and cannot create a sidecar.
        ensure!(
            data.len() >= 512
                && data.starts_with(b"SQLite format 3\0")
                && data[18..20] == [1, 1]
                && data[24..28] == data[92..96]
        );
        let size = match u16::from_be_bytes([data[16], data[17]]) {
            1 => 65536,
            n => usize::from(n),
        };
        let pages = u32::from_be_bytes(data[28..32].try_into()?);
        ensure!(
            size >= 512
                && size.is_power_of_two()
                && size.checked_mul(pages as usize) == Some(data.len())
        );
        let mut db = Connection::open_in_memory()?;
        db.deserialize_read_exact(MAIN_DB, data.as_slice(), data.len(), true)?;
        db.execute_batch(
            "PRAGMA query_only=ON; PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;",
        )?;
        db.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_COPY as i32)?;
        db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        // This comparison knows only the existing archival layout. Refuse an
        // unknown table definition rather than guessing its identity semantics.
        const DOCS: &str = "CREATE TABLE docs (
            id INTEGER PRIMARY KEY,
            path TEXT NOT NULL,
            familiar TEXT NOT NULL DEFAULT 'coven',
            chunk TEXT NOT NULL,
            chunk_offset INTEGER NOT NULL DEFAULT 0,
            content_hash TEXT NOT NULL,
            ingested_at INTEGER NOT NULL
        )";
        let schema: String = db.query_row(
            "SELECT sql FROM main.sqlite_schema WHERE name='docs' AND type='table' AND rootpage>0",
            [],
            |r| r.get(0),
        )?;
        ensure!(schema
            .split_ascii_whitespace()
            .eq(DOCS.split_ascii_whitespace()));
        Ok(db)
    }

    fn inventory(db: &Connection, scope: &Scope, chunks: Vec<(usize, String)>) -> Result<String> {
        let mut stmt = db.prepare(
            "SELECT chunk_offset,chunk,content_hash,id,ingested_at FROM main.docs NOT INDEXED
             WHERE familiar COLLATE BINARY=?1 AND path COLLATE BINARY=?2 LIMIT ?3",
        )?;
        let mut rows = stmt.query(rusqlite::params![
            scope.familiar,
            scope.recorded_path,
            MAX_ROWS + 1
        ])?;
        let mut by_offset = BTreeMap::<usize, Vec<String>>::new();
        let mut records = 0;
        while let Some(row) = rows.next()? {
            records += 1;
            ensure!(records <= MAX_ROWS);
            let offset = usize::try_from(row.get::<_, i64>(0)?)?;
            let chunk: String = row.get(1)?;
            let hash: String = row.get(2)?;
            ensure!(row.get::<_, i64>(3)? > 0);
            let _: i64 = row.get(4)?;
            ensure!(
                offset.is_multiple_of(CHUNK_SIZE - CHUNK_OVERLAP)
                    && !chunk.is_empty()
                    && chunk.trim() == chunk
                    && chunk.len() <= 4 * CHUNK_SIZE
                    && chunk.chars().count() <= CHUNK_SIZE
                    && hex_hash(&chunk) == hash
            );
            by_offset.entry(offset).or_default().push(chunk);
        }
        let (mut matching, mut different, mut missing, mut ambiguous) = (0, 0, 0, 0);
        for (offset, text) in chunks {
            match by_offset.remove(&offset).as_deref() {
                None => missing += 1,
                Some([only]) if *only == text => matching += 1,
                Some([_]) => different += 1,
                Some(_) => ambiguous += 1,
            }
        }
        let archived_only: usize = by_offset.values().map(Vec::len).sum();
        Ok(json!({
            "provenance":"legacy",
            "revision":"unknown",
            "privacy":"unknown",
            "records":records,
            "matching":matching,
            "different":different,
            "missing":missing,
            "ambiguous":ambiguous,
            "archivedOnly":archived_only
        })
        .to_string())
    }
}
