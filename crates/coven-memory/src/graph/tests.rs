use super::*;
use anyhow::Result;
use rusqlite::Connection;

use serde_json::json;
use std::{fs, path::PathBuf};

struct Fixture {
    path: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("coven-graph-{}", uuid::Uuid::new_v4()));
        Self {
            path: root.join("graph.sqlite3"),
        }
    }
    fn backup(&self, version: i64) -> PathBuf {
        self.path
            .with_file_name(format!("graph.sqlite3.pre-v{version}.bak"))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.path.parent().unwrap());
    }
}
fn scalar(conn: &Connection, sql: &str) -> i64 {
    conn.query_row(sql, [], |r| r.get(0)).unwrap()
}
fn schema(conn: &Connection) -> String {
    conn.query_row(
        "SELECT group_concat(sql, char(10) ORDER BY name) FROM sqlite_schema",
        [],
        |r| r.get(0),
    )
    .unwrap()
}
fn entry() -> LedgerEntry<'static> {
    LedgerEntry {
        op: "import",
        target_type: "system",
        target_id: "sample",
        actor_type: "agent",
        actor_id: Some("test"),
        claim_id: None,
        detail: json!({"z":1,"a":{"z":2,"a":3}}),
    }
}

#[test]
fn fresh_graph_has_migration_receipt() -> Result<()> {
    let dir = Fixture::new();
    let db = GraphStore::open(&dir.path)?;
    assert_eq!(db.verify_chain()?, None);
    assert_eq!(scalar(&db.conn, "SELECT count(*) FROM ledger WHERE seq=1 AND op='migration' AND prev_hash=printf('%064d',0)"), 1);
    Ok(())
}

#[test]
fn open_is_private_and_idempotent() -> Result<()> {
    let dir = Fixture::new();
    let db = GraphStore::open(&dir.path)?;
    let mode: String = db.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    assert_eq!(mode, "wal");
    for (pragma, value) in [
        ("synchronous", 1),
        ("busy_timeout", 5000),
        ("foreign_keys", 1),
        ("user_version", 1),
    ] {
        assert_eq!(scalar(&db.conn, &format!("PRAGMA {pragma}")), value);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let root = dir.path.parent().unwrap();
        assert_eq!(fs::metadata(root)?.permissions().mode() & 0o777, 0o700);
        for suffix in ["", "-wal", "-shm"] {
            assert_eq!(
                fs::metadata(root.join(format!("graph.sqlite3{suffix}")))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
    let before = schema(&db.conn);
    drop(db);
    let db = GraphStore::open(&dir.path)?;
    assert_eq!(schema(&db.conn), before);
    assert_eq!(scalar(&db.conn, "SELECT count(*) FROM ledger"), 1);
    assert_eq!(db.conn.total_changes(), 0);
    assert!(!dir.backup(1).exists());
    Ok(())
}

#[test]
fn stepwise_matches_fresh_and_preserves_pre_upgrade_data() -> Result<()> {
    let fresh = Fixture::new();
    let steps = Fixture::new();
    let versions = [
        migrations::MIGRATIONS[0],
        (2, "test", "CREATE TABLE extra (id INTEGER PRIMARY KEY);"),
    ];
    let expected = GraphStore::open_with(&fresh.path, &versions)?;
    fs::create_dir(steps.path.parent().unwrap())?;
    drop(Connection::open(&steps.path)?);
    let mut v1 = GraphStore::open(&steps.path)?;
    assert_eq!(
        scalar(&Connection::open(steps.backup(1))?, "PRAGMA user_version"),
        0
    );
    v1.append(entry())?;
    // Leave the original writer open so the backup must include WAL data.
    let actual = GraphStore::open_with(&steps.path, &versions)?;
    drop(v1);
    assert_eq!(schema(&actual.conn), schema(&expected.conn));
    assert_eq!(
        scalar(
            &actual.conn,
            "SELECT count(*) FROM ledger WHERE op='migration'"
        ),
        2
    );
    assert_eq!(actual.verify_chain()?, None);
    let backup = Connection::open(steps.backup(2))?;
    assert_eq!(scalar(&backup, "PRAGMA user_version"), 1);
    assert_eq!(
        scalar(&backup, "SELECT count(*) FROM ledger WHERE op='import'"),
        1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(steps.backup(2))?.permissions().mode() & 0o777,
            0o600
        );
    }
    Ok(())
}

#[test]
fn refuse_drift_missing_history_and_downgrade() -> Result<()> {
    for (sql, reason) in [
        ("UPDATE schema_migrations SET checksum='bad'", "checksum"),
        ("DELETE FROM schema_migrations", "history"),
        ("PRAGMA user_version=99", "newer"),
    ] {
        let dir = Fixture::new();
        let db = GraphStore::open(&dir.path)?;
        db.conn.execute_batch(sql)?;
        drop(db);
        let err = GraphStore::open(&dir.path).err().unwrap();
        assert!(err.to_string().contains(reason), "{err:#}");
    }
    Ok(())
}

#[test]
fn migration_and_receipt_roll_back_together() -> Result<()> {
    let dir = Fixture::new();
    let versions=[migrations::MIGRATIONS[0],(2,"bad","CREATE TABLE extra(id); CREATE TRIGGER stop BEFORE INSERT ON ledger BEGIN SELECT RAISE(ABORT,'no receipt'); END;")];
    let err = GraphStore::open_with(&dir.path, &versions).err().unwrap();
    assert!(err.to_string().contains("no receipt"), "{err:#}");
    let db = GraphStore::open(&dir.path)?;
    assert_eq!(scalar(&db.conn, "PRAGMA user_version"), 1);
    assert_eq!(
        scalar(&db.conn, "SELECT count(*) FROM schema_migrations"),
        1
    );
    assert_eq!(
        scalar(
            &db.conn,
            "SELECT count(*) FROM sqlite_schema WHERE name='extra'"
        ),
        0
    );
    Ok(())
}

#[test]
fn triggers_protect_ledger_and_curated_nodes() -> Result<()> {
    let dir = Fixture::new();
    let db = GraphStore::open(&dir.path)?;
    for sql in [
        "UPDATE ledger SET detail='x'",
        "DELETE FROM ledger",
        "INSERT OR REPLACE INTO ledger SELECT * FROM ledger WHERE seq=1",
    ] {
        assert!(db
            .conn
            .execute_batch(sql)
            .unwrap_err()
            .to_string()
            .contains("ledger is append-only"));
    }
    let insert="INSERT INTO nodes(id,kind,origin_class,familiar_id,title,privacy,asserted_seq) VALUES('x','fact','curated','a','fact','private',1)";
    assert!(db.conn.execute_batch(insert).is_err());
    db.conn
        .execute_batch(&insert.replace("curated", "observed"))?;
    assert!(db
        .conn
        .execute_batch("UPDATE nodes SET origin_class='curated'")
        .is_err());
    Ok(())
}

#[test]
fn first_broken_sequence_and_canonical_detail() -> Result<()> {
    let dir = Fixture::new();
    let mut db = GraphStore::open(&dir.path)?;
    assert_eq!(db.append(entry())?, 2);
    assert_eq!(db.append(entry())?, 3);
    let detail: String = db
        .conn
        .query_row("SELECT detail FROM ledger WHERE seq=2", [], |r| r.get(0))?;
    assert_eq!(detail, r#"{"a":{"a":3,"z":2},"z":1}"#);
    assert_eq!(db.verify_chain()?, None);
    db.conn.execute_batch(
        "DROP TRIGGER ledger_no_update; UPDATE ledger SET target_id='altered' WHERE seq>=2",
    )?;
    assert_eq!(db.verify_chain()?, Some(2));
    Ok(())
}

#[test]
fn concurrent_connections_form_one_chain() -> Result<()> {
    let dir = Fixture::new();
    let db = GraphStore::open(&dir.path)?;
    let writers = (0..4)
        .map(|_| {
            let path = dir.path.clone();
            std::thread::spawn(move || -> Result<()> {
                let mut db = GraphStore::open(&path)?;
                for _ in 0..25 {
                    db.append(entry())?;
                }
                Ok(())
            })
        })
        .collect::<Vec<_>>();
    for writer in writers {
        writer.join().unwrap()?;
    }
    assert_eq!(scalar(&db.conn, "SELECT count(*) FROM ledger"), 101);
    assert_eq!(scalar(&db.conn, "SELECT max(seq) FROM ledger"), 101);
    assert_eq!(db.verify_chain()?, None);
    Ok(())
}

#[test]
fn ulids_are_canonical_and_distinct() {
    let ids = (0..256)
        .map(|_| new_ulid())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(ids.len(), 256);
    for id in ids {
        assert_eq!(id.len(), 26);
        assert!(id.as_bytes()[0] <= b'7');
        assert!(id
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'A'..=b'H' | b'J'..=b'K' | b'M'..=b'N' | b'P'..=b'T' | b'V'..=b'Z')));
    }
}

#[test]
fn refuses_existing_backup_without_mutating_history() -> Result<()> {
    let dir = Fixture::new();
    drop(GraphStore::open(&dir.path)?);
    fs::write(dir.backup(2), b"keep")?;
    let versions = [
        migrations::MIGRATIONS[0],
        (2, "extra", "CREATE TABLE extra(id);"),
    ];
    let error = GraphStore::open_with(&dir.path, &versions).err().unwrap();
    assert!(error.to_string().contains("overwrite backup"));
    assert_eq!(fs::read(dir.backup(2))?, b"keep");
    let db = GraphStore::open(&dir.path)?;
    assert_eq!(scalar(&db.conn, "PRAGMA user_version"), 1);
    Ok(())
}

#[test]
fn detects_gaps_truncation_and_broken_links() -> Result<()> {
    for sql in [
        "DROP TRIGGER ledger_no_delete; DELETE FROM ledger WHERE seq=2",
        "DROP TRIGGER ledger_no_delete; DELETE FROM ledger WHERE seq>=2",
        "DROP TRIGGER ledger_no_update; UPDATE ledger SET prev_hash='wrong' WHERE seq=2",
        "DROP TRIGGER ledger_no_update; UPDATE ledger SET entry_hash='wrong' WHERE seq=2",
    ] {
        let dir = Fixture::new();
        let mut db = GraphStore::open(&dir.path)?;
        db.append(entry())?;
        db.append(entry())?;
        db.conn.execute_batch(sql)?;
        assert_eq!(db.verify_chain()?, Some(2), "{sql}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinked_database_and_sidecars() -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let dir = Fixture::new();
        let root = dir.path.parent().unwrap();
        fs::create_dir(root)?;
        std::os::unix::fs::symlink(
            root.join("missing"),
            root.join(format!("graph.sqlite3{suffix}")),
        )?;
        let err = GraphStore::open(&dir.path).err().unwrap();
        assert!(err.to_string().contains("symlink"), "{err:#}");
    }
    Ok(())
}

#[test]
fn v1_hash_matches_independent_sha256_vector() -> Result<()> {
    let detail = r#"{"a":{"a":3,"z":2},"z":1}"#;
    assert_eq!(
        entry().hash(&"a".repeat(64), 2, 123, detail)?,
        "cffb19c6f7a90be5ab00575b43d404977b9d7a4213b3dfb1a73d8a6b11a03182"
    );
    Ok(())
}
