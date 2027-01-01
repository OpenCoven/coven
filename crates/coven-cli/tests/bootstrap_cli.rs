use std::{
    ffi::OsString,
    fs,
    path::Path,
    process::{Command, Output},
};

use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const LEGACY_WARD_AUDIT_V013_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS ward_audit (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    event_type    TEXT    NOT NULL CHECK (event_type IN (
                      'proposal_submitted','proposal_approved','proposal_rejected',
                      'proposal_vetoed','ward_updated','validation_verdict',
                      'compaction_ledger')),
    proposal_id   TEXT,
    familiar_id   TEXT    NOT NULL,
    ward_version  TEXT,
    ward_hash     BLOB    NOT NULL,
    tier          TEXT,
    decision      TEXT    NOT NULL,
    approver      TEXT,
    diff_hash     BLOB,
    files_touched TEXT    NOT NULL, -- JSON array of surface ids
    channel       TEXT,
    thread_id     TEXT,
    submitted_at  TEXT    NOT NULL, -- RFC 3339
    decided_at    TEXT    NOT NULL, -- RFC 3339
    recorded_at   TEXT    NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX IF NOT EXISTS ward_audit_familiar_idx ON ward_audit (familiar_id, recorded_at);
CREATE INDEX IF NOT EXISTS ward_audit_event_idx    ON ward_audit (event_type, recorded_at);

CREATE TRIGGER IF NOT EXISTS ward_audit_append_only_update
BEFORE UPDATE ON ward_audit
BEGIN
    SELECT RAISE(ABORT, 'ward_audit is append-only (RFC-0001 §5.6)');
END;

CREATE TRIGGER IF NOT EXISTS ward_audit_append_only_delete
BEFORE DELETE ON ward_audit
BEGIN
    SELECT RAISE(ABORT, 'ward_audit is append-only (RFC-0001 §5.6)');
END;
"#;

fn sha256_file(path: &Path) -> String {
    let bytes = fs::read(path).expect("read file for sha256");
    let digest = Sha256::digest(&bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn run_bootstrap(
    temp: &TempDir,
    coven_home: &Path,
    args: &[&str],
    extra_env: &[(&str, OsString)],
) -> Output {
    let profile_home = temp.path().join("profile");
    let xdg_config_home = temp.path().join("xdg-config");
    let empty_path = temp.path().join("empty-path");
    let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
    command
        .args(args)
        .current_dir(temp.path())
        .env_remove("COVEN_ENGINE_BIN")
        .env_remove("COVEN_HARNESS_ADAPTER_MANIFEST")
        .env_remove("COVEN_HARNESS_ADAPTER_DIRS")
        .env_remove("COVEN_NO_CAPABILITY_CACHE")
        .env("COVEN_HOME", coven_home)
        .env("HOME", &profile_home)
        .env("USERPROFILE", &profile_home)
        .env_remove("HOMEDRIVE")
        .env_remove("HOMEPATH")
        .env("XDG_CONFIG_HOME", &xdg_config_home)
        .env("PATH", &empty_path);
    for (name, value) in extra_env {
        command.env(name, value);
    }
    command.output().expect("execute coven bootstrap")
}

fn parse_json(output: &Output) -> Value {
    assert!(
        output.status.success(),
        "bootstrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "bootstrap --json must keep stderr empty: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid bootstrap json")
}

#[test]
fn bootstrap_json_on_nonexistent_home_creates_no_state_and_matches_schema() {
    let temp = TempDir::new().expect("tempdir");
    let coven_home = temp.path().join("cold-nonexistent-home");

    let output = run_bootstrap(&temp, &coven_home, &["bootstrap", "--json"], &[]);
    let report = parse_json(&output);

    assert_eq!(report["schema"], "coven.bootstrap");
    assert_eq!(report["version"], 1);
    assert!(
        report["cli"]["version"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "cli.version must be populated: {report}"
    );
    assert!(
        report["cli"]["pinned_engine"]
            .as_str()
            .is_some_and(|v| !v.is_empty()),
        "cli.pinned_engine must be populated: {report}"
    );
    assert_eq!(report["paths"]["schema"], "coven.config.paths");
    assert_eq!(report["paths"]["version"], 1);
    assert_eq!(report["audit_schema"]["state"], "absent");
    assert_eq!(
        report["audit_schema"]["code"],
        "WARD_AUDIT_SCHEMA_STATE_ABSENT"
    );
    assert_eq!(report["engine"]["installed"], false);
    assert_eq!(report["familiars"], Value::Array(Vec::new()));

    let adapters = report["adapters"].as_array().expect("adapters array");
    let engine_adapter = adapters
        .iter()
        .find(|entry| entry["id"] == "coven-code")
        .expect("coven-code adapter declaration");
    assert_eq!(engine_adapter["run_budget"]["version"], 1);
    assert_eq!(engine_adapter["run_budget"]["flag"], "--max-turns");

    assert!(
        !coven_home.exists(),
        "coven bootstrap --json must never create COVEN_HOME"
    );
    assert!(
        !temp.path().join("xdg-config").exists(),
        "coven bootstrap --json must never create xdg-config"
    );
}

#[test]
fn bootstrap_json_on_cold_v030_store_preserves_sha256_and_creates_zero_sidecars() {
    let temp = TempDir::new().expect("tempdir");
    let coven_home = temp.path().join("cold-v030-home");
    fs::create_dir_all(&coven_home).expect("create coven_home");
    let db_path = coven_home.join("coven.sqlite3");

    {
        let conn = Connection::open(&db_path).expect("create v030 db");
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .expect("enable wal");
        conn.execute_batch(coven_threads_core::WARD_AUDIT_SCHEMA_SQL)
            .expect("seed v030 ward_audit");
    }
    assert_eq!(
        fs::read_dir(&coven_home).expect("read_dir before").count(),
        1,
        "precondition: closed store has only coven.sqlite3"
    );
    let sha_before = sha256_file(&db_path);

    let output = run_bootstrap(&temp, &coven_home, &["bootstrap", "--json"], &[]);
    let report = parse_json(&output);

    assert_eq!(report["audit_schema"]["state"], "current");
    assert_eq!(
        report["audit_schema"]["code"],
        "WARD_AUDIT_SCHEMA_STATE_CURRENT_V030"
    );
    assert_eq!(report["audit_schema"]["version"], "0.3.0");
    assert_eq!(
        fs::read_dir(&coven_home).expect("read_dir after").count(),
        1,
        "bootstrap must not create -wal, -shm, state.lock, or cache sidecars"
    );
    assert_eq!(
        sha256_file(&db_path),
        sha_before,
        "bootstrap must not mutate a single byte of coven.sqlite3"
    );
}

#[test]
fn bootstrap_json_reports_legacy_v013_and_v020_migration_required_without_mutating_bytes() {
    let temp = TempDir::new().expect("tempdir");

    // Legacy v0.1.3 store
    let v013_home = temp.path().join("legacy-v013");
    fs::create_dir_all(&v013_home).expect("create v013 dir");
    let v013_db = v013_home.join("coven.sqlite3");
    {
        let conn = Connection::open(&v013_db).expect("create v013 db");
        conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)
            .expect("seed v013");
    }
    let v013_before = sha256_file(&v013_db);
    let v013_report = parse_json(&run_bootstrap(
        &temp,
        &v013_home,
        &["bootstrap", "--json"],
        &[],
    ));
    assert_eq!(v013_report["audit_schema"]["state"], "migration_required");
    assert_eq!(
        v013_report["audit_schema"]["code"],
        "WARD_AUDIT_SCHEMA_STATE_LEGACY_V013"
    );
    assert_eq!(v013_report["audit_schema"]["version"], "0.1.3");
    assert_eq!(fs::read_dir(&v013_home).expect("v013 entries").count(), 1);
    assert_eq!(sha256_file(&v013_db), v013_before);

    // Legacy v0.2.0 store
    let v020_home = temp.path().join("legacy-v020");
    fs::create_dir_all(&v020_home).expect("create v020 dir");
    let v020_db = v020_home.join("coven.sqlite3");
    {
        let conn = Connection::open(&v020_db).expect("create v020 db");
        conn.execute_batch(LEGACY_WARD_AUDIT_V013_SQL)
            .expect("seed v013");
        conn.execute_batch(coven_threads_core::WARD_AUDIT_MIGRATION_V020_SQL)
            .expect("migrate to v020");
    }
    let v020_before = sha256_file(&v020_db);
    let v020_report = parse_json(&run_bootstrap(
        &temp,
        &v020_home,
        &["bootstrap", "--json"],
        &[],
    ));
    assert_eq!(v020_report["audit_schema"]["state"], "migration_required");
    assert_eq!(
        v020_report["audit_schema"]["code"],
        "WARD_AUDIT_SCHEMA_STATE_CURRENT_V020"
    );
    assert_eq!(v020_report["audit_schema"]["version"], "0.2.0");
    assert_eq!(fs::read_dir(&v020_home).expect("v020 entries").count(), 1);
    assert_eq!(sha256_file(&v020_db), v020_before);
}

#[test]
fn bootstrap_json_and_human_report_familiars_without_creating_sqlite() {
    let temp = TempDir::new().expect("tempdir");
    let coven_home = temp.path().join("familiars-only-home");
    fs::create_dir_all(&coven_home).expect("create coven_home");
    let workspace = temp.path().join("finch-workspace");
    fs::write(
        coven_home.join("familiars.toml"),
        format!(
            "[[familiar]]\nid = \"finch\"\nname = \"Finch\"\nworkspace = {}\n",
            serde_json::to_string(&workspace.display().to_string()).expect("encode workspace")
        ),
    )
    .expect("write familiars.toml");

    let report = parse_json(&run_bootstrap(
        &temp,
        &coven_home,
        &["bootstrap", "--json"],
        &[],
    ));
    let familiars = report["familiars"].as_array().expect("familiars array");
    assert_eq!(familiars.len(), 1);
    assert_eq!(familiars[0]["id"], "finch");
    assert_eq!(familiars[0]["name"], "Finch");
    assert_eq!(familiars[0]["workspace"], workspace.display().to_string());
    assert_eq!(fs::read_dir(&coven_home).expect("home entries").count(), 1);

    let human = run_bootstrap(&temp, &coven_home, &["bootstrap"], &[]);
    assert!(
        human.status.success(),
        "human bootstrap failed: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stdout = String::from_utf8_lossy(&human.stdout);
    assert!(stdout.contains("Coven bootstrap"));
    assert!(stdout.contains("Audit schema: absent"));
    assert!(stdout.contains("Familiars:    1"));
    assert_eq!(fs::read_dir(&coven_home).expect("home entries").count(), 1);
}

#[cfg(unix)]
#[test]
fn bootstrap_probes_engine_at_most_once_and_reuses_warm_stat_cache() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let temp = TempDir::new().expect("tempdir");
    let coven_home = temp.path().join("engine-probe-home");
    let engine_path = temp.path().join("fake-coven-code");
    let probe_log = temp.path().join("probe.log");

    let write_fake_engine = |dest: &Path, version: &str| {
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {}\nif [ \"$1\" = \"--version\" ]; then\n  printf 'coven-code {}\\n'\n  exit 0\nfi\nexit 1\n",
            probe_log.display(),
            version
        );
        fs::write(dest, script).expect("write fake engine");
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).expect("chmod fake engine");
    };

    write_fake_engine(&engine_path, "0.9.4");

    // 1. Cold bootstrap probes `--version` exactly once and creates no cache or home dir.
    let cold = parse_json(&run_bootstrap(
        &temp,
        &coven_home,
        &["bootstrap", "--json"],
        &[("COVEN_ENGINE_BIN", engine_path.as_os_str().to_owned())],
    ));
    assert_eq!(cold["engine"]["installed"], true);
    assert_eq!(cold["engine"]["version"], "0.9.4");
    assert_eq!(cold["engine"]["source"], "COVEN_ENGINE_BIN override");
    assert_eq!(cold["engine"]["path"], engine_path.display().to_string());
    assert_eq!(
        fs::read_to_string(&probe_log).expect("probe log"),
        "--version\n"
    );
    assert!(
        !coven_home.exists(),
        "cold bootstrap must remain strictly read-only"
    );

    // 2. Seed a warm stat-validated cache entry carrying `engine_version`.
    let canonical = engine_path.canonicalize().expect("canonicalize engine");
    let meta = fs::symlink_metadata(&canonical).expect("stat engine");
    let cache_dir = coven_home.join("cache");
    fs::create_dir_all(&cache_dir).expect("create cache dir");
    let cache_payload = serde_json::json!({
        "schema": "coven.engine.capabilities_cache",
        "version": 1,
        "identity": {
            "platform": "unix",
            "canonical_path": canonical.to_str().expect("utf8 path"),
            "dev": meta.dev(),
            "ino": meta.ino(),
            "ctime": meta.ctime(),
            "ctime_nsec": meta.ctime_nsec(),
            "mtime": meta.mtime(),
            "mtime_nsec": meta.mtime_nsec(),
            "size": meta.size(),
        },
        "capabilities": {
            "engine_contract_version": 1,
            "run_budget_version": 1,
            "flag": "--max-turns",
            "minimum": 1,
            "maximum": u32::MAX,
            "default": 10,
            "exhausted_outcome": "turn_budget_exhausted",
            "one_shot_exhausted_exit_code": 1,
            "stream_eof_exit_code": 0,
        },
        "engine_version": "0.9.4",
    });
    fs::write(
        cache_dir.join("engine-capabilities-v1.json"),
        serde_json::to_vec_pretty(&cache_payload).expect("encode cache"),
    )
    .expect("write cache");

    // 3. Warm bootstrap reuses the stat-validated cache with zero engine spawns.
    fs::remove_file(&probe_log).expect("clear probe log");
    let warm = parse_json(&run_bootstrap(
        &temp,
        &coven_home,
        &["bootstrap", "--json"],
        &[("COVEN_ENGINE_BIN", engine_path.as_os_str().to_owned())],
    ));
    assert_eq!(warm["engine"]["version"], "0.9.4");
    assert!(
        !probe_log.exists(),
        "warm bootstrap must not spawn engine when stat cache matches"
    );

    // 4. `COVEN_NO_CAPABILITY_CACHE=1` bypasses the warm cache and probes once.
    let opted_out = parse_json(&run_bootstrap(
        &temp,
        &coven_home,
        &["bootstrap", "--json"],
        &[
            ("COVEN_ENGINE_BIN", engine_path.as_os_str().to_owned()),
            ("COVEN_NO_CAPABILITY_CACHE", OsString::from("1")),
        ],
    ));
    assert_eq!(opted_out["engine"]["version"], "0.9.4");
    assert_eq!(
        fs::read_to_string(&probe_log).expect("probe log"),
        "--version\n"
    );

    // 5. Replacing the engine binary invalidates the cache and probes the new binary once.
    fs::remove_file(&probe_log).expect("clear probe log");
    let replacement = temp.path().join("fake-coven-code-next");
    write_fake_engine(&replacement, "0.9.5");
    fs::rename(&replacement, &engine_path).expect("swap fake engine");

    let after_swap = parse_json(&run_bootstrap(
        &temp,
        &coven_home,
        &["bootstrap", "--json"],
        &[("COVEN_ENGINE_BIN", engine_path.as_os_str().to_owned())],
    ));
    assert_eq!(after_swap["engine"]["version"], "0.9.5");
    assert_eq!(
        fs::read_to_string(&probe_log).expect("probe log"),
        "--version\n"
    );
}
