#![cfg(unix)]

use coven_memory::{db::MetaDb, MemoryDoc};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Command, Output};

const SOURCE: &str = "offline-α/decision.md";
const OLD: &str = "Observed on a physical phone.";
const CURRENT: &str = "Observed on a simulator only.";

fn hash(text: &[u8]) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Case {
    root: PathBuf,
    owner: PathBuf,
    copy: PathBuf,
    database: PathBuf,
    scope: PathBuf,
    source: PathBuf,
}

impl Drop for Case {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

impl Case {
    fn new(text: &str, records: &[(&str, &str, &str, usize)]) -> Self {
        let root = std::env::temp_dir().join(format!("memory-compare-{}", uuid::Uuid::new_v4()));
        let owner = root.join("approval");
        let copy = root.join("copy");
        for dir in [&root, &owner, &copy] {
            fs::create_dir(dir).unwrap();
            fs::set_permissions(dir, Permissions::from_mode(0o700)).unwrap();
        }
        let database = copy.join("snapshot.sqlite3");
        let original = root.join("original.sqlite3");
        {
            let db = MetaDb::open(&original).unwrap();
            for (familiar, path, chunk, offset) in records {
                db.insert(&MemoryDoc {
                    id: 0,
                    path: (*path).into(),
                    familiar: (*familiar).into(),
                    chunk: (*chunk).into(),
                    chunk_offset: *offset,
                    content_hash: hash(chunk.as_bytes()),
                    ingested_at: 0,
                })
                .unwrap();
            }
        }
        Connection::open(&original)
            .unwrap()
            .execute("VACUUM INTO ?1", [database.to_str().unwrap()])
            .unwrap();
        let source = owner.join("current.txt");
        let scope = owner.join("scope.json");
        fs::write(&source, text).unwrap();
        let case = Self {
            root,
            owner,
            copy,
            database,
            scope,
            source,
        };
        case.approve();
        case
    }

    fn approve(&self) {
        let scope = json!({
            "ownerUid": self.owner.metadata().unwrap().uid(),
            "familiar":"alpha",
            "recordedPath":SOURCE,
            "snapshotSha256":hash(&fs::read(&self.database).unwrap()),
            "currentSha256":hash(&fs::read(&self.source).unwrap())
        });
        fs::write(&self.scope, scope.to_string()).unwrap();
        for file in [&self.database, &self.source, &self.scope] {
            fs::set_permissions(file, Permissions::from_mode(0o600)).unwrap();
        }
    }

    fn snapshot(&self) -> BTreeMap<PathBuf, (u32, i64, i64, Vec<u8>)> {
        let mut result = BTreeMap::new();
        for dir in [&self.root, &self.copy, &self.owner] {
            for p in fs::read_dir(dir).unwrap() {
                let file = p.unwrap().path();
                let m = fs::symlink_metadata(&file).unwrap();
                let data = if m.is_file() {
                    fs::read(&file).unwrap()
                } else {
                    Vec::new()
                };
                result.insert(file, (m.mode(), m.mtime(), m.mtime_nsec(), data));
            }
        }
        result
    }

    fn run(&self, extra: &[&str]) -> Output {
        let before = self.snapshot();
        let result = Command::new(env!("CARGO_BIN_EXE_coven-memory"))
            .args(["compare", "--owner"])
            .arg(&self.owner)
            .arg("--copy")
            .arg(&self.copy)
            .args(extra)
            .env("HOME", &self.root)
            .current_dir(&self.root)
            .output()
            .unwrap();
        assert_eq!(before, self.snapshot(), "the comparison changed an input");
        result
    }

    fn read(&self) -> Value {
        let output = self.run(&[]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        assert!(output.stdout.len() <= 512);
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn denied(&self) {
        let output = self.run(&[]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, b"Error: archival comparison unavailable\n");
    }
}

fn report(rows: u64, matched: u64, changed: u64, missing: u64, ambiguous: u64) -> Value {
    json!({"provenance":"legacy","revision":"unknown","privacy":"unknown",
        "records":rows,"matching":matched,"different":changed,
        "missing":missing,"ambiguous":ambiguous,"archivedOnly":0})
}

#[test]
fn exact_origin_only_and_no_hidden_counts() {
    let absent = Case::new(CURRENT, &[]).read();
    assert_eq!(absent, report(0, 0, 0, 1, 0));
    let hidden = Case::new(
        CURRENT,
        &[
            ("omega", SOURCE, CURRENT, 0),
            ("alpha", "independent.md", CURRENT, 0),
        ],
    );
    assert_eq!(hidden.read(), absent);
    let exact = Case::new(
        CURRENT,
        &[("alpha", SOURCE, CURRENT, 0), ("omega", SOURCE, OLD, 0)],
    );
    assert_eq!(exact.read(), report(1, 1, 0, 0, 0));
    assert_eq!(exact.read(), report(1, 1, 0, 0, 0));
    let changed = Case::new(CURRENT, &[("alpha", SOURCE, OLD, 0)]);
    assert_eq!(changed.read(), report(1, 0, 1, 0, 0));
    for latest in [OLD, CURRENT] {
        let mixed = Case::new(
            latest,
            &[("alpha", SOURCE, OLD, 0), ("alpha", SOURCE, CURRENT, 0)],
        );
        assert_eq!(mixed.read(), report(2, 0, 0, 0, 1));
    }
}

#[test]
fn compares_historical_scalar_offsets_without_claiming_exact_file_identity() {
    let text = "🙂".repeat(320) + &"é".repeat(81);
    let first = "🙂".repeat(320) + &"é".repeat(80);
    let end = "é".repeat(81);
    let case = Case::new(
        &text,
        &[("alpha", SOURCE, &first, 0), ("alpha", SOURCE, &end, 320)],
    );
    assert_eq!(case.read(), report(2, 2, 0, 0, 0));
    let trimmed = Case::new(&format!("  {CURRENT}  "), &[("alpha", SOURCE, CURRENT, 0)]);
    assert_eq!(trimmed.read(), report(1, 1, 0, 0, 0));
}

#[test]
fn scope_owner_and_input_must_match_before_database_access() {
    let case = Case::new(CURRENT, &[("alpha", SOURCE, CURRENT, 0)]);
    let original: Value = serde_json::from_slice(&fs::read(&case.scope).unwrap()).unwrap();
    for (key, value) in [
        (
            "ownerUid",
            json!(original["ownerUid"].as_u64().unwrap() + 1),
        ),
        ("familiar", json!("*")),
        ("recordedPath", json!("")),
        ("approval", json!(true)),
        ("currentSha256", json!("f".repeat(64))),
        ("snapshotSha256", json!("0".repeat(64))),
    ] {
        let mut wrong = original.clone();
        wrong[key] = value;
        fs::write(&case.scope, wrong.to_string()).unwrap();
        case.denied();
    }
    case.approve();
    fs::write(&case.source, OLD).unwrap();
    case.denied();
    case.approve();
    fs::set_permissions(&case.owner, Permissions::from_mode(0o755)).unwrap();
    case.denied();
    fs::set_permissions(&case.owner, Permissions::from_mode(0o700)).unwrap();
    fs::set_permissions(&case.scope, Permissions::from_mode(0o644)).unwrap();
    case.denied();
    case.approve();
    let replaced = case.root.join("pointer");
    fs::rename(&case.source, &replaced).unwrap();
    symlink(replaced, &case.source).unwrap();
    case.denied();
}

#[test]
fn damaged_missing_unstable_or_live_inputs_are_unavailable() {
    let case = Case::new(CURRENT, &[("alpha", SOURCE, CURRENT, 0)]);
    for option in ["--db", "--index"] {
        let out = case.run(&[option, "must-not-exist"]);
        assert!(!out.status.success() && out.stdout.is_empty());
        assert_eq!(out.stderr, b"Error: archival comparison unavailable\n");
    }
    let wal = case.copy.join("snapshot.sqlite3-wal");
    fs::write(&wal, b"incomplete").unwrap();
    case.denied();
    fs::remove_file(wal).unwrap();
    Connection::open(&case.database)
        .unwrap()
        .execute("UPDATE docs SET content_hash='wrong'", [])
        .unwrap();
    case.approve();
    case.denied();
    fs::write(&case.database, b"not a complete copy").unwrap();
    case.approve();
    case.denied();
    fs::remove_file(&case.database).unwrap();
    case.denied();
}
#[test]
fn unmatched_archival_windows_are_visible_and_duplicates_cannot_claim_a_revision() {
    let past = Case::new(
        CURRENT,
        &[("alpha", SOURCE, CURRENT, 0), ("alpha", SOURCE, OLD, 320)],
    );
    let mut expected = report(2, 1, 0, 0, 0);
    expected["archivedOnly"] = json!(1);
    assert_eq!(past.read(), expected);
    let duplicate = Case::new(
        CURRENT,
        &[("alpha", SOURCE, CURRENT, 0), ("alpha", SOURCE, CURRENT, 0)],
    );
    assert_eq!(duplicate.read(), report(2, 0, 0, 0, 1));
}

#[test]
fn row_limits_follow_selection_and_ignore_out_of_scope_damage() {
    let mut rows = vec![("omega", SOURCE, OLD, 999); 513];
    rows.push(("alpha", SOURCE, CURRENT, 0));
    let case = Case::new(CURRENT, &rows);
    assert_eq!(case.read(), report(1, 1, 0, 0, 0));
    {
        let mut db = Connection::open(&case.database).unwrap();
        let tx = db.transaction().unwrap();
        tx.execute("DELETE FROM docs WHERE familiar='omega'", [])
            .unwrap();
        for _ in 1..512 {
            tx.execute("INSERT INTO docs(path,familiar,chunk,chunk_offset,content_hash,ingested_at)
                        SELECT path,familiar,chunk,chunk_offset,content_hash,ingested_at FROM docs LIMIT 1",[]).unwrap();
        }
        tx.commit().unwrap();
    }
    case.approve();
    assert_eq!(case.read(), report(512, 0, 0, 0, 1));
    Connection::open(&case.database)
        .unwrap()
        .execute(
            "INSERT INTO docs(path,familiar,chunk,chunk_offset,content_hash,ingested_at)
         SELECT path,familiar,chunk,chunk_offset,content_hash,ingested_at FROM docs LIMIT 1",
            [],
        )
        .unwrap();
    case.approve();
    case.denied();
}

#[test]
fn reject_impostor_schema_redirection_and_oversized_sources() {
    let case = Case::new(CURRENT, &[("alpha", SOURCE, CURRENT, 0)]);
    Connection::open(&case.database)
        .unwrap()
        .execute_batch(
            "ALTER TABLE docs RENAME TO prior;
         CREATE TABLE docs AS SELECT * FROM prior;",
        )
        .unwrap();
    case.approve();
    case.denied();

    let case = Case::new(CURRENT, &[("alpha", SOURCE, CURRENT, 0)]);
    let alias = case.root.join("alias.sqlite3");
    fs::hard_link(&case.database, &alias).unwrap();
    case.denied();
    fs::remove_file(&alias).unwrap();
    let store = case.root.join("database");
    fs::rename(&case.copy, &store).unwrap();
    symlink(store, &case.copy).unwrap();
    case.denied();

    Case::new(&"z".repeat(65537), &[]).denied();
    Case::new("  \n", &[]).denied();
}

#[test]
fn a_second_invocation_requires_the_approved_copy_and_nonempty_source() {
    let case = Case::new(CURRENT, &[("alpha", SOURCE, CURRENT, 0)]);
    assert_eq!(case.read(), report(1, 1, 0, 0, 0));
    let old = fs::read(&case.database).unwrap();
    Connection::open(&case.database)
        .unwrap()
        .execute("DELETE FROM docs", [])
        .unwrap();
    case.denied();
    fs::write(&case.database, old).unwrap();
    assert_eq!(case.read(), report(1, 1, 0, 0, 0));
    fs::write(&case.source, OLD).unwrap();
    case.denied();
    case.approve();
    assert_eq!(case.read(), report(1, 0, 1, 0, 0));
}
