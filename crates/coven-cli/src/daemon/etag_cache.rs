//! Store-revision-guarded ETag cache for pure-SQLite `GET /sessions` polls.
//!
//! Conditional `GET` responses (#1153) normally execute the full SQLite query,
//! serialize the JSON body (~1.4 MB on active profiles), and BLAKE3-hash it
//! before returning `304 Not Modified`. For unchanged `GET /sessions` and
//! `GET /api/v1/sessions` polls, inspecting the SQLite database file header
//! (`file_change_counter`), WAL header, and SHM `WalIndexHdr` detects any local
//! or external SQLite commit in microseconds so matching `If-None-Match` polls
//! short-circuit directly to `304 Not Modified`.
use std::collections::HashMap;
use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const MAX_CACHE_ENTRIES: usize = 64;
/// Strictly shorter than `STALE_CREATED_REAP_INTERVAL_SECS` (60 s) so
/// periodic reaping in `list_sessions_response` is never starved while steady
/// high-frequency polling still hits the cache almost every time.
const MAX_CACHE_ENTRY_AGE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WalStamp {
    file: FileStamp,
    /// First 32 bytes of `coven.sqlite3-wal`: magic, format, page size,
    /// checkpoint sequence, salts, and header checksum.
    header: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ShmStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    /// Both copies of SQLite's 48-byte `WalIndexHdr` (`0..48` and `48..96`)
    /// must match for a consistent committed state; capturing the verified
    /// 48-byte header catches every WAL commit (`iChange`, `mxFrame`, salts,
    /// and checksums), including frame overwrites after a passive checkpoint.
    header: [u8; 48],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StoreFileRevision {
    db: FileStamp,
    /// SQLite database header bytes `24..28` (`file_change_counter`), which
    /// increment on every rollback-journal commit and every checkpoint.
    db_change_counter: [u8; 4],
    wal: Option<WalStamp>,
    shm: Option<ShmStamp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct EtagCacheKey {
    coven_home: PathBuf,
    canonical_target: String,
}

struct CachedEtag {
    revision: StoreFileRevision,
    etag: String,
    stored_at: Instant,
}

static SESSION_ETAG_CACHE: OnceLock<Mutex<HashMap<EtagCacheKey, CachedEtag>>> = OnceLock::new();

fn cache() -> &'static Mutex<HashMap<EtagCacheKey, CachedEtag>> {
    SESSION_ETAG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Returns a cache key if `method` + `path` is a pure-SQLite sessions listing
/// eligible for revision-guarded `304 Not Modified` short-circuiting.
pub(super) fn sessions_etag_cache_key(
    coven_home: &Path,
    method: &str,
    path: &str,
) -> Option<EtagCacheKey> {
    if method != "GET" {
        return None;
    }
    let (route_path, query) = crate::api_routes::split_path_query(path);
    let crate::api_routes::ApiRoute::Route(normalized) =
        crate::api_routes::normalize_api_route(route_path)
    else {
        return None;
    };
    if normalized.as_ref() != "/sessions" {
        return None;
    }
    let canonical_target = match query {
        Some(query) => format!("/sessions?{query}"),
        None => "/sessions".to_owned(),
    };
    Some(EtagCacheKey {
        coven_home: coven_home.to_path_buf(),
        canonical_target,
    })
}

/// Captures an on-disk revision fingerprint of `coven.sqlite3`, `-wal`, and
/// `-shm`. Returns `None` if the database does not exist yet, is a symlink,
/// is mid-write (mismatched SHM header copies), or has an unrecovered WAL
/// without a SHM index — forcing the caller to fall through to SQLite.
pub(super) fn capture_store_revision(coven_home: &Path) -> Option<StoreFileRevision> {
    let db_path = crate::api::store_path(coven_home);
    let (db_stamp, db_change_counter) = read_db_stamp(&db_path)?;
    let wal_path = sidecar_path(&db_path, "-wal");
    let shm_path = sidecar_path(&db_path, "-shm");

    let wal = read_wal_stamp(&wal_path)?;
    let shm = read_shm_stamp(&shm_path)?;

    // A non-empty WAL without a valid SHM index means WAL recovery has not run
    // yet; never serve a cached ETag against unrecovered WAL frames.
    if wal.as_ref().is_some_and(|w| w.file.len > 0) && shm.is_none() {
        return None;
    }

    Some(StoreFileRevision {
        db: db_stamp,
        db_change_counter,
        wal,
        shm,
    })
}

/// Looks up a cached `ETag` matching `current_revision` and not older than
/// `MAX_CACHE_ENTRY_AGE`.
pub(super) fn lookup_cached_etag(
    key: &EtagCacheKey,
    current_revision: &StoreFileRevision,
) -> Option<String> {
    let guard = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    let entry = guard.get(key)?;
    if entry.revision == *current_revision && entry.stored_at.elapsed() < MAX_CACHE_ENTRY_AGE {
        Some(entry.etag.clone())
    } else {
        None
    }
}

/// Stores a newly computed `ETag` observed while `revision` remained stable
/// across the read.
pub(super) fn store_cached_etag(key: EtagCacheKey, revision: StoreFileRevision, etag: String) {
    let mut guard = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    if guard.len() >= MAX_CACHE_ENTRIES && !guard.contains_key(&key) {
        if let Some(oldest_key) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.stored_at)
            .map(|(k, _)| k.clone())
        {
            guard.remove(&oldest_key);
        }
    }
    guard.insert(
        key,
        CachedEtag {
            revision,
            etag,
            stored_at: Instant::now(),
        },
    );
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn file_stamp_from_meta(meta: &std::fs::Metadata) -> Option<FileStamp> {
    if !meta.file_type().is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn read_db_stamp(db_path: &Path) -> Option<(FileStamp, [u8; 4])> {
    let meta = std::fs::symlink_metadata(db_path).ok()?;
    let stamp = file_stamp_from_meta(&meta)?;
    if stamp.len < 100 {
        return None;
    }
    let mut file = File::open(db_path).ok()?;
    let mut counter = [0_u8; 4];
    file.seek(SeekFrom::Start(24)).ok()?;
    file.read_exact(&mut counter).ok()?;
    Some((stamp, counter))
}

/// Returns `Some(None)` if the WAL does not exist, `Some(Some(stamp))` if it
/// is readable and consistent, or `None` if it is a symlink/partial/unreadable.
fn read_wal_stamp(wal_path: &Path) -> Option<Option<WalStamp>> {
    let meta = match std::fs::symlink_metadata(wal_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    let stamp = file_stamp_from_meta(&meta)?;
    if stamp.len == 0 {
        return Some(Some(WalStamp {
            file: stamp,
            header: None,
        }));
    }
    if stamp.len < 32 {
        return None;
    }
    let mut file = File::open(wal_path).ok()?;
    let mut header = [0_u8; 32];
    file.read_exact(&mut header).ok()?;
    Some(Some(WalStamp {
        file: stamp,
        header: Some(header),
    }))
}

/// Returns `Some(None)` if the SHM file does not exist, `Some(Some(stamp))` if
/// both copies of SQLite's 48-byte `WalIndexHdr` match, or `None` if a write
/// is mid-flight or the file is unreadable/unusual.
fn read_shm_stamp(shm_path: &Path) -> Option<Option<ShmStamp>> {
    let meta = match std::fs::symlink_metadata(shm_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    if !meta.file_type().is_file() || meta.len() < 96 {
        return None;
    }
    let mut file = File::open(shm_path).ok()?;
    let mut buf = [0_u8; 96];
    file.read_exact(&mut buf).ok()?;
    if buf[..48] != buf[48..96] {
        return None;
    }
    let mut header = [0_u8; 48];
    header.copy_from_slice(&buf[..48]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(Some(ShmStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            header,
        }))
    }
    #[cfg(not(unix))]
    {
        Some(Some(ShmStamp { header }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sessions_get_routes_are_eligible_for_etag_short_circuit() {
        let home = Path::new("/tmp/coven-etag-key-test");
        let a = sessions_etag_cache_key(home, "GET", "/sessions").expect("/sessions eligible");
        let b = sessions_etag_cache_key(home, "GET", "/api/v1/sessions")
            .expect("/api/v1/sessions eligible");
        assert_eq!(a, b);
        assert_ne!(
            sessions_etag_cache_key(home, "GET", "/api/v1/sessions?limit=50"),
            Some(a)
        );
        assert!(sessions_etag_cache_key(home, "POST", "/api/v1/sessions").is_none());
        assert!(sessions_etag_cache_key(home, "GET", "/api/v1/overview").is_none());
        assert!(sessions_etag_cache_key(home, "GET", "/api/v1/health").is_none());
        assert!(sessions_etag_cache_key(home, "GET", "/api/v1/sessions/abc").is_none());
    }

    #[test]
    fn store_revision_changes_immediately_on_sqlite_write() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = crate::api::store_path(temp.path());
        let conn = crate::store::open_store(&db_path).expect("open store");
        let rev_before = capture_store_revision(temp.path()).expect("initial revision");

        conn.execute(
            "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                "sess-etag-1",
                "/tmp",
                "codex",
                "etag test",
                "running",
                "2026-01-01T00:00:00Z",
                "2026-01-01T00:00:00Z",
            ],
        )
        .expect("insert session");

        let rev_after = capture_store_revision(temp.path()).expect("post-write revision");
        assert_ne!(
            rev_before, rev_after,
            "SQLite commit must invalidate the cached store revision immediately"
        );
    }
}
