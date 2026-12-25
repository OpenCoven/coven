//! Conditional session polling uses an independent SQLite connection to
//! invalidate cached tags after any committed write, including CLI writes.
//! Without a stable revision, always compute the response normally.
use crate::store::pool::StoreRevision;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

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
        let pool = crate::store::pool::StorePool::default();
        let rev_before = pool.revision(&db_path).expect("initial revision");

        assert_eq!(Some(rev_before), pool.revision(&db_path));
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

        let rev_after = pool.revision(&db_path).expect("post-write revision");
        assert_ne!(
            rev_before, rev_after,
            "SQLite commit must invalidate the cached store revision immediately"
        );
    }

    #[test]
    fn session_poll_preserves_cross_process_wal_visibility() -> anyhow::Result<()> {
        const CHILD: &str = "COVEN_TEST_SESSION_POLL_CHILD";
        if let Some(home) = std::env::var_os(CHILD) {
            let conn = crate::store::open_store(&crate::api::store_path(Path::new(&home)))?;
            conn.execute("INSERT INTO poll_probe VALUES (2)", [])?;
            return Ok(());
        }
        let home = tempfile::tempdir()?;
        let path = crate::api::store_path(home.path());
        let conn = crate::store::open_store(&path)?;
        conn.execute_batch(
            "CREATE TABLE poll_probe(value INTEGER); INSERT INTO poll_probe VALUES (1);",
        )?;
        let pool = crate::store::pool::StorePool::default();
        let before = pool.revision(&path).expect("initial revision");
        let child = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "daemon::etag_cache::tests::session_poll_preserves_cross_process_wal_visibility",
                "--nocapture",
            ])
            .env(CHILD, home.path())
            .output()?;
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        let after = pool.revision(&path).expect("external revision");
        assert_ne!(before, after);
        conn.execute("INSERT INTO poll_probe VALUES (3)", [])?;
        for reader in [&conn, &crate::store::open_store(&path)?] {
            assert_eq!(
                reader.query_row("SELECT sum(value) FROM poll_probe", [], |r| r
                    .get::<_, i64>(0))?,
                6
            );
        }
        let current = pool.revision(&path).expect("local commit");
        assert_ne!(after, current);
        pool.clear();
        assert_ne!(current, pool.revision(&path).expect("fresh observer"));
        drop(pool);
        drop(conn);
        let reopened = crate::store::open_store(&path)?;
        assert_eq!(
            reopened.query_row("SELECT sum(value) FROM poll_probe", [], |r| r
                .get::<_, i64>(0))?,
            6
        );
        Ok(())
    }
}
