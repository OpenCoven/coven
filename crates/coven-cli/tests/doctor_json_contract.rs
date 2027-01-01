#[path = "fixtures/sqlite_store_fixtures.rs"]
mod sqlite_store_fixtures;

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn coven_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_coven"))
}

fn isolated_doctor_command(
    root: &Path,
    project: &Path,
    coven_home: &Path,
    args: &[&str],
) -> Command {
    let fake_home = root.join("user-home");
    let mut command = Command::new(coven_bin());
    command
        .args(args)
        .current_dir(project)
        .env("COVEN_HOME", coven_home)
        .env("HOME", &fake_home)
        .env("USERPROFILE", &fake_home)
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .env("PATH", OsString::new())
        .env("COVEN_ENGINE_BIN", root.join("missing-engine"))
        .env_remove("COVEN_HARNESS_ADAPTER_MANIFEST")
        .env_remove("COVEN_HARNESS_ADAPTER_DIRS")
        .env_remove("COVEN_SETTINGS_PATH");
    command
}

fn toml_path(path: &Path) -> String {
    format!(
        "\"{}\"",
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\"', "\\\"")
    )
}

fn assert_single_json_document(output: &Output) -> anyhow::Result<Value> {
    let stdout = std::str::from_utf8(&output.stdout)?;
    anyhow::ensure!(
        output.stderr.is_empty(),
        "doctor --json must keep stderr empty; got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(stdout).map_err(Into::into)
}

#[test]
fn doctor_json_is_stable_redacted_and_stdout_pure() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("private-project-name");
    let coven_home = temp.path().join("private-coven-home");
    fs::create_dir_all(project.join(".git"))?;
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(temp.path().join("user-home"))?;
    fs::create_dir_all(temp.path().join("xdg-config"))?;
    let shared_repo = temp.path().join("private-shared-repo");
    let missing_repo = temp.path().join("private-missing-repo");
    fs::create_dir_all(shared_repo.join(".git"))?;
    fs::write(
        coven_home.join("repos.toml"),
        format!(
            "[repos.alias_a]\npath = {}\n\
             [repos.alias_b]\npath = {}\n\
             [repos.missing]\npath = {}\n",
            toml_path(&shared_repo),
            toml_path(&shared_repo),
            toml_path(&missing_repo),
        ),
    )?;

    let first = isolated_doctor_command(
        temp.path(),
        &project,
        &coven_home,
        &["--color", "always", "doctor", "--json"],
    )
    .output()?;
    assert_eq!(first.status.code(), Some(1));
    let first_json = assert_single_json_document(&first)?;

    let keys: BTreeSet<_> = first_json
        .as_object()
        .expect("doctor output must be an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "blocking",
            "checks",
            "mobileDirectConnection",
            "mobileRelayConnection",
            "nextSteps",
            "ok",
            "project",
            "store",
        ])
    );
    for (field, transport) in [
        ("mobileDirectConnection", "direct"),
        ("mobileRelayConnection", "relay"),
    ] {
        assert_eq!(
            first_json[field],
            serde_json::json!({
                "state": "offline", "transport": transport,
            })
        );
    }
    assert_eq!(first_json["ok"], false);
    assert_eq!(first_json["blocking"], true);
    assert_eq!(first_json["store"], "<coven-home>");
    assert_eq!(first_json["project"], "<project>");

    let checks = first_json["checks"].as_array().expect("checks array");
    assert!(!checks.is_empty());
    let check_ids: Vec<_> = checks
        .iter()
        .map(|check| check["id"].as_str().expect("check id"))
        .collect();
    assert_eq!(
        check_ids,
        vec![
            // First on purpose: if a shadowed install is answering, every
            // check below it describes a different binary than the operator
            // thinks they are running.
            "install:conflicts",
            "store",
            "daemon",
            "repo:alias_a",
            "repo:alias_b",
            "repo:missing",
            "harness:codex",
            "harness:claude",
            "harness:coven-code",
            "harness:copilot",
            "harnesses",
            "engine",
            "familiars",
            "orders",
            "credentials:codex",
            "credentials:claude",
            "credentials:copilot",
        ],
        "Doctor check ordering is part of the JSON compatibility contract"
    );
    for check in checks {
        let check = check.as_object().expect("check object");
        assert!(check.get("id").is_some_and(Value::is_string));
        assert!(check.get("message").is_some_and(Value::is_string));
        assert!(check
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|status| matches!(status, "pass" | "warn" | "fail")));
        assert!(check.get("hint").is_none_or(Value::is_string));
    }
    for id in ["repo:alias_a", "repo:alias_b"] {
        let check = checks
            .iter()
            .find(|check| check["id"] == id)
            .expect("aliased repository check");
        assert_eq!(check["status"], "pass");
        assert_eq!(check["message"], "<repo>");
    }
    let missing = checks
        .iter()
        .find(|check| check["id"] == "repo:missing")
        .expect("missing repository check");
    assert_eq!(missing["status"], "fail");
    assert_eq!(
        missing["message"],
        "<repo> is missing or not a git repository"
    );
    assert_eq!(missing["hint"], "fix the path in <repos-config>");
    let familiars = checks
        .iter()
        .find(|check| check["id"] == "familiars")
        .expect("familiars check");
    assert_eq!(familiars["status"], "pass");
    assert_eq!(
        familiars["message"],
        "none configured (<familiars-manifest>)"
    );
    assert!(first_json["nextSteps"]
        .as_array()
        .is_some_and(|steps| !steps.is_empty() && steps.iter().all(Value::is_string)));

    let stdout = String::from_utf8(first.stdout)?;
    assert!(
        !stdout.contains('\u{1b}'),
        "JSON must never contain ANSI escapes"
    );
    assert!(!stdout.contains(&temp.path().display().to_string()));
    assert!(!stdout.contains("private-project-name"));
    assert!(!stdout.contains("private-coven-home"));

    let second = isolated_doctor_command(temp.path(), &project, &coven_home, &["doctor", "--json"])
        .output()?;
    assert_eq!(second.status.code(), Some(1));
    assert_eq!(assert_single_json_document(&second)?, first_json);
    Ok(())
}

#[cfg(unix)]
#[test]
fn doctor_counts_command_and_directory_symlinks_once() -> anyhow::Result<()> {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir()?;
    let root = temp.path();
    let home = root.join("coven-home");
    let bin = root.join("bin");
    let linked = root.join("linked");
    let shim = root.join("shim");
    fs::create_dir(root.join("user-home"))?;
    fs::create_dir(&bin)?;
    fs::create_dir(&shim)?;
    symlink(coven_bin(), bin.join("coven"))?;
    symlink(&bin, &linked)?;
    symlink(bin.join("coven"), shim.join("coven"))?;
    let path = std::env::join_paths([&linked, &shim, &bin])?;

    let prose = isolated_doctor_command(root, root, &home, &["doctor"])
        .env("PATH", &path)
        .output()?;
    let text = std::str::from_utf8(&prose.stdout)?;
    assert!(
        text.contains(&format!("Install: {}", linked.join("coven").display())),
        "{text}"
    );
    assert!(!text.contains("remove:"), "{text}");

    let json = isolated_doctor_command(root, root, &home, &["doctor", "--json"])
        .env("PATH", &path)
        .output()?;
    let report = assert_single_json_document(&json)?;
    let check = &report["checks"][0];
    assert_eq!(check["id"], "install:conflicts");
    assert_eq!(check["status"], "pass");
    Ok(())
}

#[test]
fn doctor_json_rejects_trailing_arguments_without_stdout() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let project = temp.path().join("project");
    let coven_home = temp.path().join("coven-home");
    fs::create_dir_all(project.join(".git"))?;
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(temp.path().join("user-home"))?;

    let output = isolated_doctor_command(
        temp.path(),
        &project,
        &coven_home,
        &["doctor", "--json", "unexpected"],
    )
    .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("unexpected argument"),
        "clap should explain the invalid argument: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn compatibility_report_precedes_initialization_and_redacts_store_errors() -> anyhow::Result<()> {
    let scratch = tempfile::tempdir()?;
    let root = scratch.path();
    let home = root.join("private-profile-marker");
    let probe = || -> anyhow::Result<Value> {
        let output =
            isolated_doctor_command(root, root, &home, &["doctor", "--compatibility", "--json"])
                .output()?;
        assert!(output.status.success());
        let report = assert_single_json_document(&output)?;
        assert_eq!(report["format"], "coven.runtime.compatibility.v1");
        assert!(!report.to_string().contains("private-profile-marker"));
        assert!(!report.to_string().contains("private-data-marker"));
        Ok(report)
    };
    assert_eq!(probe()?["wardAudit"]["state"], "absent");
    assert!(!home.exists());
    fs::create_dir(&home)?;
    let path = home.join("coven.sqlite3");
    fs::write(&path, "private-data-marker")?;
    assert_eq!(probe()?["wardAudit"]["state"], "damaged");
    assert_eq!(fs::read_to_string(&path)?, "private-data-marker");
    assert_eq!(fs::read_dir(&home)?.count(), 1);
    Ok(())
}

#[test]
fn doctor_json_reports_missing_healthy_busy_unreadable_corrupt_and_permission_denied_stores(
) -> anyhow::Result<()> {
    use rusqlite::{Connection, ErrorCode, OpenFlags};
    use std::time::Duration;

    let find_check = |report: &Value, id: &str| -> Value {
        report["checks"]
            .as_array()
            .expect("checks array")
            .iter()
            .find(|check| check["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("missing check {id} in {report}"))
    };

    let run_doctor_json =
        |root: &Path, coven_home: &Path| -> anyhow::Result<(Option<i32>, Value)> {
            let project = root.join("project");
            fs::create_dir_all(project.join(".git"))?;
            fs::create_dir_all(root.join("user-home"))?;
            fs::create_dir_all(root.join("xdg-config"))?;
            let output = isolated_doctor_command(root, &project, coven_home, &["doctor", "--json"])
                .output()?;
            let json = assert_single_json_document(&output)?;
            Ok((output.status.code(), json))
        };

    // 1. Missing store control: stays absent, store check passes.
    let missing_root = tempfile::tempdir()?;
    let missing_home = missing_root.path().join("private-missing-home");
    fs::create_dir_all(&missing_home)?;
    let (_, missing_json) = run_doctor_json(missing_root.path(), &missing_home)?;
    let missing_store = find_check(&missing_json, "store");
    assert_eq!(missing_store["status"], "pass");
    assert!(!missing_home
        .join(sqlite_store_fixtures::STORE_FILE_NAME)
        .exists());
    assert!(!missing_json.to_string().contains("private-missing-home"));

    // 2. Healthy closed WAL store control: passes, stays closed, hash unchanged.
    let healthy_root = tempfile::tempdir()?;
    let healthy_home = healthy_root.path().join("private-healthy-home");
    fs::create_dir_all(&healthy_home)?;
    let healthy_db =
        sqlite_store_fixtures::create_healthy_wal_store(&healthy_home, "private-healthy-row")?;
    let healthy_digest = sqlite_store_fixtures::sha256_file(&healthy_db)?;
    let (_, healthy_json) = run_doctor_json(healthy_root.path(), &healthy_home)?;
    let healthy_store = find_check(&healthy_json, "store");
    assert_eq!(healthy_store["status"], "pass");
    assert_eq!(
        find_check(&healthy_json, "daemon")["hint"],
        "run: coven daemon start"
    );
    assert_eq!(
        sqlite_store_fixtures::sha256_file(&healthy_db)?,
        healthy_digest
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = healthy_home.join(format!(
            "{}{suffix}",
            sqlite_store_fixtures::STORE_FILE_NAME
        ));
        assert!(
            !sidecar.exists(),
            "doctor must not create SQLite sidecar {sidecar:?} for a closed WAL store"
        );
    }
    assert!(!healthy_json.to_string().contains("private-healthy-row"));
    assert!(!healthy_json.to_string().contains("private-healthy-home"));

    // 3. Synthetic 4,096-'A' unreadable store (#2325 reproduction): fails with
    //    SQLite error 26, differs from healthy stopped profile, suppresses
    //    `coven daemon start` hint, preserves exact bytes, and leaks nothing.
    let unreadable_root = tempfile::tempdir()?;
    let unreadable_home = unreadable_root.path().join("private-unreadable-home");
    fs::create_dir_all(&unreadable_home)?;
    let unreadable_db = sqlite_store_fixtures::create_synthetic_unreadable_store(&unreadable_home)?;
    let unreadable_digest = sqlite_store_fixtures::sha256_file(&unreadable_db)?;
    let (code, unreadable_json) = run_doctor_json(unreadable_root.path(), &unreadable_home)?;
    assert_eq!(code, Some(1));
    assert_ne!(unreadable_json, healthy_json);
    let unreadable_store = find_check(&unreadable_json, "store");
    assert_eq!(unreadable_store["status"], "fail");
    assert!(unreadable_store["message"]
        .as_str()
        .is_some_and(|m| m.contains("SQLite error 26")));
    assert!(unreadable_store["hint"]
        .as_str()
        .is_some_and(|h| h.contains("preserve coven.sqlite3") && !h.contains("coven reset")));
    assert_ne!(
        find_check(&unreadable_json, "daemon")["hint"],
        "run: coven daemon start"
    );
    assert_eq!(
        sqlite_store_fixtures::sha256_file(&unreadable_db)?,
        unreadable_digest
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = unreadable_home.join(format!(
            "{}{suffix}",
            sqlite_store_fixtures::STORE_FILE_NAME
        ));
        assert!(
            !sidecar.exists(),
            "doctor must not create SQLite sidecar {sidecar:?} for an unreadable store"
        );
    }
    assert!(!unreadable_json
        .to_string()
        .contains("private-unreadable-home"));

    // 4. Corrupt SQLite B-tree store (SQLite error 11): fails without leaking rows.
    let corrupt_root = tempfile::tempdir()?;
    let corrupt_home = corrupt_root.path().join("private-corrupt-home");
    fs::create_dir_all(&corrupt_home)?;
    let corrupt_db = sqlite_store_fixtures::create_corrupt_sqlite_store(
        &corrupt_home,
        "private-corrupt-row-sentinel",
    )?;
    let corrupt_digest = sqlite_store_fixtures::sha256_file(&corrupt_db)?;
    let (code, corrupt_json) = run_doctor_json(corrupt_root.path(), &corrupt_home)?;
    assert_eq!(code, Some(1));
    let corrupt_store = find_check(&corrupt_json, "store");
    assert_eq!(corrupt_store["status"], "fail");
    assert!(corrupt_store["message"]
        .as_str()
        .is_some_and(|m| m.contains("SQLite error 11")));
    assert_eq!(
        sqlite_store_fixtures::sha256_file(&corrupt_db)?,
        corrupt_digest
    );
    let corrupt_text = corrupt_json.to_string();
    for marker in [
        "private-corrupt-home",
        "private-corrupt-row-sentinel",
        "synthetic_private_rows",
    ] {
        assert!(
            !corrupt_text.contains(marker),
            "doctor JSON leaked a private store marker"
        );
    }

    // 5. Busy/locked store control: warns with SQLite error 5 (never false
    //    corruption), preserves lock and bytes, passes after rollback.
    let busy_root = tempfile::tempdir()?;
    let busy_home = busy_root.path().join("private-busy-home");
    fs::create_dir_all(&busy_home)?;
    let busy_db = sqlite_store_fixtures::create_healthy_rollback_store(
        &busy_home,
        "private-busy-row-sentinel",
    )?;
    let busy_digest = sqlite_store_fixtures::sha256_file(&busy_db)?;
    let writer = Connection::open(&busy_db)?;
    writer.execute_batch("BEGIN EXCLUSIVE;")?;
    let (_, busy_json) = run_doctor_json(busy_root.path(), &busy_home)?;
    let busy_store = find_check(&busy_json, "store");
    assert_eq!(busy_store["status"], "warn");
    assert!(busy_store["message"]
        .as_str()
        .is_some_and(|m| m.contains("SQLite error 5")));
    assert!(busy_store["hint"]
        .as_str()
        .is_some_and(|h| h.contains("coven daemon status")));
    assert!(!busy_json.to_string().contains("private-busy-row-sentinel"));
    // Verify lock is still held after doctor ran in its own process.
    let reader = Connection::open_with_flags(&busy_db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    reader.busy_timeout(Duration::from_millis(50))?;
    let lock_err = reader
        .query_row("SELECT count(*) FROM main.sqlite_schema", [], |row| {
            row.get::<_, i64>(0)
        })
        .expect_err("exclusive lock must still be active");
    assert_eq!(lock_err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
    writer.execute_batch("ROLLBACK;")?;
    drop(reader);
    drop(writer);
    assert_eq!(sqlite_store_fixtures::sha256_file(&busy_db)?, busy_digest);
    sqlite_store_fixtures::assert_sqlite_integrity_ok(&busy_db)?;
    let (_, recovered_json) = run_doctor_json(busy_root.path(), &busy_home)?;
    assert_eq!(find_check(&recovered_json, "store")["status"], "pass");

    // 6. Permission-denied store control (Unix non-root).
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        let perm_root = tempfile::tempdir()?;
        let perm_home = perm_root.path().join("private-perm-home");
        fs::create_dir_all(&perm_home)?;
        let perm_db =
            sqlite_store_fixtures::create_healthy_wal_store(&perm_home, "private-perm-row")?;
        let perm_digest = sqlite_store_fixtures::sha256_file(&perm_db)?;
        let guard =
            sqlite_store_fixtures::PermissionRestoreGuard::restrict(perm_db.clone(), 0o000, 0o600)?;
        let (code, perm_json) = run_doctor_json(perm_root.path(), &perm_home)?;
        drop(guard);
        assert_eq!(code, Some(1));
        let perm_store = find_check(&perm_json, "store");
        assert_eq!(perm_store["status"], "fail");
        assert!(perm_store["message"]
            .as_str()
            .is_some_and(|m| m.contains("permission denied")));
        assert_ne!(
            find_check(&perm_json, "daemon")["hint"],
            "run: coven daemon start"
        );
        assert_eq!(sqlite_store_fixtures::sha256_file(&perm_db)?, perm_digest);
        assert!(!perm_json.to_string().contains("private-perm-home"));
        assert!(!perm_json.to_string().contains("private-perm-row"));
    }

    Ok(())
}
