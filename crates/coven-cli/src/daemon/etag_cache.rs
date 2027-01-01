//! Store-revision-guarded ETag cache for pure-SQLite `GET /sessions` polls.
//!
//! Conditional `GET` responses (#1153) normally execute the full SQLite query,
//! serialize the JSON body (~1.4 MB on active profiles), and BLAKE3-hash it
//! before returning `304 Not Modified`. For unchanged `GET /sessions` and
//! `GET /api/v1/sessions` polls, observing SQLite's `PRAGMA data_version`
//! through the daemon's pooled read-only observer connection detects any local
//! or external SQLite commit without opening or closing `.sqlite3`, `-wal`, or
//! `-shm` files outside SQLite (which on POSIX releases `fcntl` advisory locks
//! held by other SQLite connections in the same process).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::store::pool::{StorePool, StoreRevision};

const MAX_CACHE_ENTRIES: usize = 64;
/// Strictly shorter than `STALE_CREATED_REAP_INTERVAL_SECS` (60 s) so
/// periodic reaping in `list_sessions_response` is never starved while steady
/// high-frequency polling still hits the cache almost every time.
const MAX_CACHE_ENTRY_AGE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct EtagCacheKey {
    coven_home: PathBuf,
    canonical_target: String,
}

struct CachedEtag {
    revision: StoreRevision,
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

/// Captures SQLite's current revision through the pool's dedicated read-only
/// observer connection. Returns `None` if no pool is attached, the store does
/// not exist yet, the observer is busy, or SQLite reports contention/error —
/// forcing the caller to fall through to a normal SQLite query.
pub(super) fn capture_store_revision(
    coven_home: &Path,
    pool: Option<&StorePool>,
) -> Option<StoreRevision> {
    let pool = pool?;
    let db_path = crate::api::store_path(coven_home);
    pool.observe_store_revision(&db_path).ok().flatten()
}

/// Looks up a cached `ETag` matching `current_revision` and not older than
/// `MAX_CACHE_ENTRY_AGE`.
pub(super) fn lookup_cached_etag(
    key: &EtagCacheKey,
    current_revision: &StoreRevision,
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
pub(super) fn store_cached_etag(key: EtagCacheKey, revision: StoreRevision, etag: String) {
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
        let pool = StorePool::default();
        let rev_before =
            capture_store_revision(temp.path(), Some(&pool)).expect("initial revision");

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

        let rev_after =
            capture_store_revision(temp.path(), Some(&pool)).expect("post-write revision");
        assert_ne!(
            rev_before, rev_after,
            "SQLite commit must invalidate the cached store revision immediately"
        );
    }

    #[test]
    fn capture_store_revision_falls_back_without_pool_or_store() {
        let temp = tempfile::tempdir().expect("tempdir");
        let pool = StorePool::default();
        assert_eq!(capture_store_revision(temp.path(), None), None);
        assert_eq!(capture_store_revision(temp.path(), Some(&pool)), None);
        assert!(
            !crate::api::store_path(temp.path()).exists(),
            "revision capture must not create a missing store"
        );
    }

    #[test]
    fn etag_cache_preserves_hits_on_uncommitted_writes_and_invalidates_on_commit_or_clear() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = crate::api::store_path(temp.path());
        let writer = crate::store::open_store(&db_path).expect("open store");
        let pool = StorePool::default();
        let key =
            sessions_etag_cache_key(temp.path(), "GET", "/api/v1/sessions").expect("cache key");

        let rev_initial =
            capture_store_revision(temp.path(), Some(&pool)).expect("initial revision");
        store_cached_etag(key.clone(), rev_initial, "\"etag-v1\"".to_owned());
        assert_eq!(
            lookup_cached_etag(&key, &rev_initial).as_deref(),
            Some("\"etag-v1\"")
        );

        writer
            .execute_batch(
                "BEGIN IMMEDIATE;
                 INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES ('sess-pending', '/tmp', 'codex', 'pending', 'running', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');",
            )
            .expect("begin uncommitted write");
        let rev_uncommitted =
            capture_store_revision(temp.path(), Some(&pool)).expect("uncommitted revision");
        assert_eq!(rev_uncommitted, rev_initial);
        assert_eq!(
            lookup_cached_etag(&key, &rev_uncommitted).as_deref(),
            Some("\"etag-v1\""),
            "uncommitted write must keep cached ETag valid"
        );

        writer.execute_batch("ROLLBACK;").expect("rollback");
        let rev_rolled_back =
            capture_store_revision(temp.path(), Some(&pool)).expect("rolled-back revision");
        assert_eq!(rev_rolled_back, rev_initial);
        assert_eq!(
            lookup_cached_etag(&key, &rev_rolled_back).as_deref(),
            Some("\"etag-v1\""),
            "rolled-back write must keep cached ETag valid"
        );

        writer
            .execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "sess-committed",
                    "/tmp",
                    "codex",
                    "committed",
                    "running",
                    "2026-01-01T00:00:00Z",
                    "2026-01-01T00:00:00Z",
                ],
            )
            .expect("commit session");
        let rev_committed =
            capture_store_revision(temp.path(), Some(&pool)).expect("committed revision");
        assert_ne!(rev_committed, rev_initial);
        assert_eq!(
            lookup_cached_etag(&key, &rev_committed),
            None,
            "committed write must invalidate cached ETag"
        );

        store_cached_etag(key.clone(), rev_committed, "\"etag-v2\"".to_owned());
        assert_eq!(
            lookup_cached_etag(&key, &rev_committed).as_deref(),
            Some("\"etag-v2\"")
        );

        pool.clear();
        let rev_after_clear =
            capture_store_revision(temp.path(), Some(&pool)).expect("post-clear revision");
        assert_ne!(rev_after_clear, rev_committed);
        assert_eq!(
            lookup_cached_etag(&key, &rev_after_clear),
            None,
            "clearing the pool must invalidate cached ETags via a new observer generation"
        );
    }

    #[test]
    fn capture_store_revision_preserves_cross_process_wal_locks_and_detects_external_commits() {
        const CHILD_STORE_ENV: &str = "COVEN_TEST_ETAG_CROSS_PROCESS_DB";
        if let Some(db_path) = std::env::var_os(CHILD_STORE_ENV) {
            let db_path = PathBuf::from(db_path);
            let conn = crate::store::open_store(&db_path).expect("child open store");
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
                .expect("child count sessions");
            assert_eq!(count, 1, "child must see parent's committed WAL session");
            conn.execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "external-commit",
                    "/tmp",
                    "codex",
                    "external commit",
                    "running",
                    "2026-01-01T00:00:01Z",
                    "2026-01-01T00:00:01Z",
                ],
            )
            .expect("child insert session");
            return;
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = crate::api::store_path(temp.path());
        let parent_conn = crate::store::open_store(&db_path).expect("parent open store");
        parent_conn
            .execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "parent-before-poll",
                    "/tmp",
                    "codex",
                    "parent initial",
                    "running",
                    "2026-01-01T00:00:00Z",
                    "2026-01-01T00:00:00Z",
                ],
            )
            .expect("parent insert initial session");

        let pool = StorePool::default();
        let rev_before =
            capture_store_revision(temp.path(), Some(&pool)).expect("initial revision");
        assert_eq!(
            capture_store_revision(temp.path(), Some(&pool)),
            Some(rev_before),
            "repeated revision poll stays stable before external write"
        );

        let child = std::process::Command::new(std::env::current_exe().expect("test exe"))
            .args([
                "--exact",
                "daemon::etag_cache::tests::capture_store_revision_preserves_cross_process_wal_locks_and_detects_external_commits",
                "--nocapture",
            ])
            .env(CHILD_STORE_ENV, &db_path)
            .output()
            .expect("spawn external sqlite writer");
        assert!(
            child.status.success(),
            "external sqlite writer failed:\n{}\n{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );

        #[cfg(unix)]
        {
            let mut wal = db_path.as_os_str().to_os_string();
            wal.push("-wal");
            let mut shm = db_path.as_os_str().to_os_string();
            shm.push("-shm");
            assert!(
                Path::new(&wal).exists() && Path::new(&shm).exists(),
                "child exit must not unlink WAL/SHM while parent holds SQLite locks"
            );
        }

        let rev_after_child =
            capture_store_revision(temp.path(), Some(&pool)).expect("post-child revision");
        assert_ne!(
            rev_after_child, rev_before,
            "external process commit must invalidate cached store revision"
        );

        let seen_by_parent: i64 = parent_conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .expect("parent read after child exit must not fail with SQLITE_IOERR");
        assert_eq!(seen_by_parent, 2);

        parent_conn
            .execute(
                "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    "parent-after-child",
                    "/tmp",
                    "codex",
                    "parent follow-up",
                    "running",
                    "2026-01-01T00:00:02Z",
                    "2026-01-01T00:00:02Z",
                ],
            )
            .expect("parent follow-up write must succeed cleanly");

        let rev_after_parent =
            capture_store_revision(temp.path(), Some(&pool)).expect("post-parent revision");
        assert_ne!(rev_after_parent, rev_after_child);

        pool.clear();
        drop(parent_conn);

        let verify = crate::store::open_existing_store_read_only(&db_path)
            .expect("reopen stopped store")
            .expect("stopped store exists");
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity check");
        assert_eq!(integrity, "ok");
        let mut fk_stmt = verify
            .prepare("PRAGMA foreign_key_check")
            .expect("prepare foreign_key_check");
        let fk_rows = fk_stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("run foreign_key_check")
            .count();
        assert_eq!(
            fk_rows, 0,
            "stopped store must have zero foreign key errors"
        );
        let total: i64 = verify
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .expect("count stopped sessions");
        assert_eq!(total, 3);
    }

    #[test]
    fn concurrent_writers_and_polling_readers_remain_monotonic_and_intact() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = crate::api::store_path(temp.path());
        drop(crate::store::open_store(&db_path).expect("initialize store"));

        let pool = Arc::new(StorePool::default());
        let done = Arc::new(AtomicBool::new(false));
        let writers = 4_usize;
        let commits_per_writer = 40_usize;
        let expected_total = (writers * commits_per_writer) as i64;

        let mut writer_handles = Vec::with_capacity(writers);
        for writer_idx in 0..writers {
            let db_path = db_path.clone();
            writer_handles.push(std::thread::spawn(move || {
                let conn = crate::store::open_store(&db_path).expect("writer open store");
                for seq in 0..commits_per_writer {
                    let id = format!("concurrent-w{writer_idx}-s{seq}");
                    conn.execute(
                        "INSERT INTO sessions (id, project_root, harness, title, status, created_at, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        rusqlite::params![
                            id,
                            "/tmp",
                            "codex",
                            "concurrent write",
                            "running",
                            "2026-01-01T00:00:00Z",
                            "2026-01-01T00:00:00Z",
                        ],
                    )
                    .expect("concurrent writer commit");
                }
            }));
        }

        let mut reader_handles = Vec::with_capacity(6);
        for _ in 0..6 {
            let home = temp.path().to_path_buf();
            let db_path = db_path.clone();
            let pool = Arc::clone(&pool);
            let done = Arc::clone(&done);
            reader_handles.push(std::thread::spawn(move || {
                let mut last_count = 0_i64;
                let mut last_rev: Option<StoreRevision> = None;
                let mut polls = 0_usize;
                while !done.load(Ordering::Acquire) || polls < 20 {
                    let rev_before = capture_store_revision(&home, Some(&pool));
                    let count: i64 = pool
                        .with_read_connection(&db_path, |conn| {
                            Ok(conn
                                .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?)
                        })
                        .expect("pooled read during contention");
                    assert!(
                        count >= last_count,
                        "concurrent reader went backwards: {count} < {last_count}"
                    );
                    if let (Some(prev), Some(curr)) = (last_rev, rev_before) {
                        if curr.observer_generation() == prev.observer_generation() {
                            assert!(
                                curr.data_version() >= prev.data_version(),
                                "data_version went backwards on same observer generation"
                            );
                        }
                    }
                    last_count = count;
                    if rev_before.is_some() {
                        last_rev = rev_before;
                    }
                    polls += 1;
                }
                assert!(polls >= 20);
            }));
        }

        for handle in writer_handles {
            handle.join().expect("writer thread");
        }
        done.store(true, Ordering::Release);
        for handle in reader_handles {
            handle.join().expect("reader thread");
        }

        pool.clear();
        let verify = crate::store::open_existing_store_read_only(&db_path)
            .expect("reopen stopped store")
            .expect("stopped store exists");
        let integrity: String = verify
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .expect("integrity check");
        assert_eq!(integrity, "ok");
        let mut fk_stmt = verify
            .prepare("PRAGMA foreign_key_check")
            .expect("prepare foreign_key_check");
        let fk_rows = fk_stmt
            .query_map([], |row| row.get::<_, String>(0))
            .expect("run foreign_key_check")
            .count();
        assert_eq!(fk_rows, 0);
        let total: i64 = verify
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
            .expect("count sessions");
        assert_eq!(total, expected_total);
    }
}
