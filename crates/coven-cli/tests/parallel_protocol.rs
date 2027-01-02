#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

#[test]
fn wt_creates_sibling_worktree_and_lists_protocol_state() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let output = repo.coven(["wt", "feature/demo"])?;
    assert_success("coven wt feature/demo", &output);

    let worktree = repo.path.with_extension("wt").join("feature-demo");
    assert!(
        worktree.join(".git").exists(),
        "expected worktree at {}",
        worktree.display()
    );
    assert_eq!(
        repo.git_in(&worktree, ["branch", "--show-current"])?,
        "feature/demo"
    );

    let list = repo.coven(["wt", "--list"])?;
    assert_success("coven wt --list", &list);
    assert_stdout_contains("coven wt --list", &list, "feature/demo");
    assert_stdout_contains("coven wt --list", &list, "feature-demo");
    Ok(())
}

#[test]
fn wt_list_does_not_run_repo_local_fsmonitor_hook() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let create = repo.coven(["wt", "feature/demo"])?;
    assert_success("coven wt feature/demo", &create);

    let marker = repo.path.join("fsmonitor-ran");
    let hook = repo.path.join("fsmonitor-hook.sh");
    fs::write(
        &hook,
        format!("#!/bin/sh\nprintf ran > {}\n", marker.display()),
    )?;
    let mut permissions = fs::metadata(&hook)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&hook, permissions)?;
    repo.git_os(["config", "core.fsmonitor"], [&hook])?;

    let list = repo.coven(["wt", "--list"])?;
    assert_success("coven wt --list", &list);
    assert!(
        !marker.exists(),
        "coven wt --list must not execute repo-local core.fsmonitor hooks"
    );
    Ok(())
}

#[test]
fn claim_acquire_blocks_other_agent_until_release() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;

    let acquired = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("claim acquire by cody", &acquired);
    assert_stdout_contains("claim acquire by cody", &acquired, "claimed feature/demo");

    let blocked = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure("claim acquire by sage", &blocked);
    assert_stderr_contains("claim acquire by sage", &blocked, "claimed by cody");

    let status = repo.coven(["claim", "status"])?;
    assert_success("claim status", &status);
    assert_stdout_contains("claim status", &status, "feature/demo");
    assert_stdout_contains("claim status", &status, "cody");

    let released = repo.coven_with_env(
        ["claim", "release", "feature/demo"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("claim release by cody", &released);

    let reacquired = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_success("claim acquire by sage after release", &reacquired);
    Ok(())
}

#[test]
fn maintenance_fence_blocks_claim_mutations_and_releases_cleanly() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let acquired = repo.coven(["maintenance", "acquire", "cave-delete", "--json"])?;
    assert_success("maintenance acquire", &acquired);
    let owner: serde_json::Value = serde_json::from_slice(&acquired.stdout)?;
    let generation = owner["owner"]["generation"]
        .as_str()
        .expect("maintenance acquire returns fenced generation");

    let blocked = repo.coven_with_env(
        ["claim", "acquire", "issue-538"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_failure("claim acquire while fenced", &blocked);
    assert_stderr_contains(
        "claim acquire while fenced",
        &blocked,
        "repository maintenance",
    );

    let released = repo.coven(["maintenance", "release", "cave-delete", generation])?;
    assert_success("maintenance release", &released);
    let claim = repo.coven_with_env(
        ["claim", "acquire", "issue-538"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("claim acquire after maintenance release", &claim);
    Ok(())
}

#[test]
fn protocol_fixture_ignores_inherited_maintenance_participant() -> anyhow::Result<()> {
    let output = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "maintenance_fence_blocks_claim_mutations_and_releases_cleanly",
            "--nocapture",
        ])
        .env(
            "COVEN_MAINTENANCE_PARTICIPANT",
            r#"{"id":"foreign-fixture","generation":"synthetic-generation"}"#,
        )
        .output()?;
    assert_stdout_contains(
        "inherited participant regression",
        &output,
        "running 1 test",
    );
    assert_success("fixture with inherited foreign participant", &output);
    Ok(())
}

#[test]
fn maintenance_acquire_rejects_explicit_foreign_participant() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let output = repo.coven_with_env(
        ["maintenance", "acquire", "cave-delete", "--json"],
        [(
            "COVEN_MAINTENANCE_PARTICIPANT",
            r#"{"id":"foreign-fixture","generation":"synthetic-generation"}"#,
        )],
    )?;
    assert_failure(
        "maintenance acquire with explicit foreign participant",
        &output,
    );
    assert_stderr_contains(
        "maintenance acquire with explicit foreign participant",
        &output,
        "maintenance participant is stale, missing, or mismatched",
    );
    Ok(())
}

#[test]
fn default_claim_identity_blocks_same_user_in_another_worktree() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let first_worktree = repo.add_worktree("first-session", "feature/first-session")?;
    let second_worktree = repo.add_worktree("second-session", "feature/second-session")?;

    let acquired = repo.coven_in_with_env(
        &first_worktree,
        ["claim", "acquire", "issue-demo"],
        [("USER", "val")],
    )?;
    assert_success("claim acquire from first worktree", &acquired);

    let blocked = repo.coven_in_with_env(
        &second_worktree,
        ["claim", "acquire", "issue-demo"],
        [("USER", "val")],
    )?;
    assert_failure("claim acquire from second worktree", &blocked);
    assert_stderr_contains(
        "claim acquire from second worktree",
        &blocked,
        "already claimed by val@first-session",
    );
    assert_eq!(
        repo.claim_field("issue-demo", "agent_id")?,
        "val@first-session"
    );
    Ok(())
}

#[test]
fn default_claim_identity_supports_same_worktree_lifecycle() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let worktree = repo.add_worktree("one-session", "feature/one-session")?;
    let env = [("USER", "val")];

    let acquired = repo.coven_in_with_env(&worktree, ["claim", "acquire", "issue-demo"], env)?;
    assert_success("claim acquire with fallback identity", &acquired);
    assert_eq!(
        repo.claim_field("issue-demo", "agent_id")?,
        "val@one-session"
    );

    let heartbeat = repo.coven_in_with_env(&worktree, ["claim", "heartbeat", "issue-demo"], env)?;
    assert_success("claim heartbeat with fallback identity", &heartbeat);

    let released = repo.coven_in_with_env(&worktree, ["claim", "release", "issue-demo"], env)?;
    assert_success("claim release with fallback identity", &released);
    assert!(
        !repo.claim_path("issue-demo")?.exists(),
        "release should remove the claim"
    );
    Ok(())
}

#[test]
fn default_claim_identity_handles_blank_user() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let worktree = repo.add_worktree("one-session", "feature/one-session")?;
    let env = [("USER", "   "), ("COVEN_AGENT_ID", "   ")];

    let acquired = repo.coven_in_with_env(&worktree, ["claim", "acquire", "issue-demo"], env)?;
    assert_success("claim acquire with blank user", &acquired);
    assert_eq!(
        repo.claim_field("issue-demo", "agent_id")?,
        "unknown-agent@one-session"
    );

    let heartbeat = repo.coven_in_with_env(&worktree, ["claim", "heartbeat", "issue-demo"], env)?;
    assert_success("claim heartbeat with blank user", &heartbeat);

    let released = repo.coven_in_with_env(&worktree, ["claim", "release", "issue-demo"], env)?;
    assert_success("claim release with blank user", &released);
    assert!(
        !repo.claim_path("issue-demo")?.exists(),
        "release should remove the claim"
    );
    Ok(())
}

#[test]
fn explicit_agent_identity_remains_authoritative_across_worktrees() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let first_worktree = repo.add_worktree("first-session", "feature/first-session")?;
    let second_worktree = repo.add_worktree("second-session", "feature/second-session")?;
    let env = [("COVEN_AGENT_ID", "cody")];

    let acquired =
        repo.coven_in_with_env(&first_worktree, ["claim", "acquire", "issue-demo"], env)?;
    assert_success("claim acquire with explicit identity", &acquired);

    let refreshed =
        repo.coven_in_with_env(&second_worktree, ["claim", "acquire", "issue-demo"], env)?;
    assert_success("claim refresh with explicit identity", &refreshed);
    assert_eq!(repo.claim_field("issue-demo", "agent_id")?, "cody");
    Ok(())
}

#[test]
fn concurrent_claim_acquire_yields_exactly_one_winner() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;

    // A read-then-write acquire lets every racer observe a free slot and
    // then overwrite the others, so each one is told it holds the claim.
    let results = repo.race_acquire("feature/demo", &["cody", "sage", "nova", "kitty"], [])?;

    let winners: Vec<&str> = results
        .iter()
        .filter(|(_, output)| output.status.success())
        .map(|(agent, _)| *agent)
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "expected exactly one winner, got {winners:?}"
    );

    // The agent that was told it won must be the one recorded on disk.
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, winners[0]);

    for (agent, output) in results.iter().filter(|(agent, _)| *agent != winners[0]) {
        assert_failure(&format!("claim acquire by {agent}"), output);
        assert_stderr_contains(
            &format!("claim acquire by {agent}"),
            output,
            "already claimed by",
        );
    }
    Ok(())
}

#[test]
fn concurrent_takeover_of_expired_claim_yields_exactly_one_winner() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;

    // Seed a claim that is already expired, so every racer is entitled to
    // take it over. Replacing an existing file cannot be arbitrated by an
    // exclusive create, which makes this the path most likely to double-win.
    let seeded = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [
            ("COVEN_AGENT_ID", "ghost"),
            ("COVEN_CLAIM_TTL_SECONDS", "1"),
        ],
    )?;
    assert_success("claim acquire by ghost", &seeded);
    let claim_path = repo.claim_path("feature/demo")?;
    let expired = fs::read_to_string(&claim_path)?
        .lines()
        .map(|line| {
            if line.starts_with("expires_at=") {
                "expires_at=0"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&claim_path, format!("{expired}\n"))?;

    let results = repo.race_acquire("feature/demo", &["cody", "sage", "nova", "kitty"], [])?;

    let winners: Vec<&str> = results
        .iter()
        .filter(|(_, output)| output.status.success())
        .map(|(agent, _)| *agent)
        .collect();
    assert_eq!(
        winners.len(),
        1,
        "expected exactly one winner taking over the expired claim, got {winners:?}"
    );
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, winners[0]);
    Ok(())
}

#[test]
fn claim_acquire_by_the_same_agent_extends_its_own_claim() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;

    let first = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [
            ("COVEN_AGENT_ID", "cody"),
            ("COVEN_CLAIM_TTL_SECONDS", "60"),
        ],
    )?;
    assert_success("first claim acquire by cody", &first);
    let first_expiry: u64 = repo.claim_field("feature/demo", "expires_at")?.parse()?;

    let again = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [
            ("COVEN_AGENT_ID", "cody"),
            ("COVEN_CLAIM_TTL_SECONDS", "6000"),
        ],
    )?;
    assert_success("re-acquire by the same agent", &again);

    let second_expiry: u64 = repo.claim_field("feature/demo", "expires_at")?.parse()?;
    assert!(
        second_expiry > first_expiry,
        "re-acquiring should extend the owner's claim: {first_expiry} -> {second_expiry}"
    );
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, "cody");
    Ok(())
}

#[test]
fn claim_acquire_does_not_steal_an_incomplete_claim() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let claims_dir = repo.claims_dir()?;
    fs::create_dir_all(&claims_dir)?;
    let claim_path = claims_dir.join("feature-demo");
    fs::write(&claim_path, "")?;

    let acquire = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure("claim acquire while initial write is incomplete", &acquire);
    assert_stderr_contains(
        "claim acquire while initial write is incomplete",
        &acquire,
        "contended",
    );
    assert_eq!(fs::read(&claim_path)?, b"");
    Ok(())
}

#[test]
fn claim_acquire_recovers_an_abandoned_incomplete_claim() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let claims_dir = repo.claims_dir()?;
    fs::create_dir_all(&claims_dir)?;
    let claim_path = claims_dir.join("feature-demo");
    fs::write(&claim_path, "")?;
    fs::File::options()
        .write(true)
        .open(&claim_path)?
        .set_times(
            fs::FileTimes::new()
                .set_accessed(SystemTime::UNIX_EPOCH)
                .set_modified(SystemTime::UNIX_EPOCH),
        )?;

    let acquire = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_success("claim acquire after abandoned initial write", &acquire);
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, "sage");
    Ok(())
}

#[test]
fn claim_release_rejects_an_incomplete_claim() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    fs::create_dir_all(repo.claims_dir()?)?;
    fs::write(repo.claims_dir()?.join("feature-demo"), "")?;

    let release = repo.coven_with_env(
        ["claim", "release", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure("claim release while initial write is incomplete", &release);
    assert_stderr_contains(
        "claim release while initial write is incomplete",
        &release,
        "incomplete",
    );
    Ok(())
}

#[test]
fn claim_heartbeat_rejects_an_incomplete_claim() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    fs::create_dir_all(repo.claims_dir()?)?;
    fs::write(repo.claims_dir()?.join("feature-demo"), "")?;

    let heartbeat = repo.coven_with_env(
        ["claim", "heartbeat", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure(
        "claim heartbeat while initial write is incomplete",
        &heartbeat,
    );
    assert_stderr_contains(
        "claim heartbeat while initial write is incomplete",
        &heartbeat,
        "incomplete",
    );
    Ok(())
}

#[test]
fn claim_acquire_respects_live_takeover_lock_when_claim_is_missing() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let claims_dir = repo.claims_dir()?;
    fs::create_dir_all(&claims_dir)?;
    fs::write(claims_dir.join("@feature-demo.takeover"), "")?;

    let acquire = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure("claim acquire during takeover", &acquire);
    assert_stderr_contains("claim acquire during takeover", &acquire, "contended");
    assert!(!claims_dir.join("feature-demo").exists());
    Ok(())
}

#[test]
fn claim_status_ignores_leftover_internal_files() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let acquired = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("claim acquire by cody", &acquired);

    // Staging and lock files use the reserved `@`-prefixed namespace; a crash
    // mid-takeover can leave one behind and it must not read as a claim.
    let claims_dir = repo.claims_dir()?;
    fs::write(claims_dir.join("@feature-demo.takeover"), "")?;
    fs::write(
        claims_dir.join("@feature-demo.write.1.2"),
        "branch=feature/demo\nagent_id=stale\nacquired_at=0\nexpires_at=0\n",
    )?;

    let status = repo.coven(["claim", "status"])?;
    assert_success("claim status", &status);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        !stdout.contains("stale"),
        "claim status must ignore internal files, got:\n{stdout}"
    );
    assert_eq!(
        stdout.lines().filter(|line| line.contains("cody")).count(),
        1,
        "expected exactly one claim row, got:\n{stdout}"
    );
    Ok(())
}

#[test]
fn claim_status_lists_real_dot_prefixed_claims() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    fs::create_dir_all(repo.claims_dir()?)?;
    fs::write(
        repo.claims_dir()?.join(".foo"),
        "branch=.foo\nagent_id=dotty\nacquired_at=0\nexpires_at=9999999999\n",
    )?;

    let status = repo.coven(["claim", "status"])?;
    assert_success("claim status", &status);
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains(".foo"),
        "claim status should list real dot-prefixed claims, got:\n{stdout}"
    );
    assert!(
        stdout.contains("dotty"),
        "claim status should show the dot-prefixed claim owner, got:\n{stdout}"
    );
    Ok(())
}

#[test]
fn claim_status_lists_real_claim_matching_staging_filename_shape() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let acquired = repo.coven_with_env(
        ["claim", "acquire", ".feature.write.123.456"],
        [("COVEN_AGENT_ID", "dotty")],
    )?;
    assert_success("claim acquire by dotty", &acquired);

    let status = repo.coven(["claim", "status"])?;
    assert_success("claim status", &status);
    assert_stdout_contains("claim status", &status, ".feature.write.123.456");
    assert_stdout_contains("claim status", &status, "dotty");
    Ok(())
}

#[test]
fn installed_hooks_block_primary_commits_and_claim_conflicts() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;

    let install = repo.coven(["hooks", "install"])?;
    assert_success("hooks install", &install);

    fs::write(repo.path.join("main.txt"), "blocked\n")?;
    let blocked_main = repo.git_output(["commit", "-am", "blocked on main"], [])?;
    assert_failure("commit on main", &blocked_main);
    assert_stderr_contains(
        "commit on main",
        &blocked_main,
        "Coven Parallel Work Protocol",
    );

    let allowed_main = repo.git_output(
        ["commit", "-am", "explicit main commit"],
        [("COVEN_ALLOW_PRIMARY_COMMIT", "1")],
    )?;
    assert_success("commit on main with override", &allowed_main);

    repo.git(["checkout", "-b", "feature/demo"])?;
    let claim = repo.coven_with_env(
        ["claim", "acquire", "feature/demo"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("claim feature/demo", &claim);

    fs::write(repo.path.join("main.txt"), "conflict\n")?;
    let blocked_claim = repo.git_output(
        ["commit", "-am", "blocked by claim"],
        [("COVEN_AGENT_ID", "sage")],
    )?;
    assert_failure("commit with another agent claim", &blocked_claim);
    assert_stderr_contains(
        "commit with another agent claim",
        &blocked_claim,
        "claimed by cody",
    );

    let allowed_claim = repo.git_output(
        ["commit", "-am", "allowed by owner"],
        [("COVEN_AGENT_ID", "cody")],
    )?;
    assert_success("commit with owning claim", &allowed_claim);
    Ok(())
}

#[test]
fn managed_hook_uses_worktree_scoped_default_identity() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let install = repo.coven(["hooks", "install"])?;
    assert_success("hooks install", &install);

    repo.git(["checkout", "-b", "feature/demo"])?;
    let owner_env = [("USER", "val")];
    let claim = repo.coven_with_env(["claim", "acquire", "feature/demo"], owner_env)?;
    assert_success("claim feature/demo with fallback identity", &claim);
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, "val@project");

    fs::write(repo.path.join("main.txt"), "allowed\n")?;
    let allowed = repo.git_output(["commit", "-am", "allowed by fallback owner"], owner_env)?;
    assert_success("commit with fallback owning identity", &allowed);

    let released = repo.coven_with_env(["claim", "release", "feature/demo"], owner_env)?;
    assert_success("release fallback-owned claim", &released);
    let other_worktree = repo.add_worktree("other-session", "feature/other-session")?;
    let other_claim = repo.coven_in_with_env(
        &other_worktree,
        ["claim", "acquire", "feature/demo"],
        owner_env,
    )?;
    assert_success("claim from another worktree", &other_claim);

    fs::write(repo.path.join("main.txt"), "blocked\n")?;
    let blocked = repo.git_output(["commit", "-am", "blocked by other worktree"], owner_env)?;
    assert_failure("commit against another worktree's claim", &blocked);
    assert_stderr_contains(
        "commit against another worktree's claim",
        &blocked,
        "claimed by val@other-session",
    );
    Ok(())
}

#[test]
fn managed_hook_treats_blank_explicit_agent_id_as_unset() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let install = repo.coven(["hooks", "install"])?;
    assert_success("hooks install", &install);

    repo.git(["checkout", "-b", "feature/demo"])?;
    let env = [("USER", "val"), ("COVEN_AGENT_ID", "   ")];
    let claim = repo.coven_with_env(["claim", "acquire", "feature/demo"], env)?;
    assert_success("claim with blank explicit identity", &claim);
    assert_eq!(repo.claim_field("feature/demo", "agent_id")?, "val@project");

    fs::write(repo.path.join("main.txt"), "allowed\n")?;
    let allowed = repo.git_output(["commit", "-am", "allowed by fallback owner"], env)?;
    assert_success("commit with blank explicit identity", &allowed);
    Ok(())
}

#[test]
fn installed_pre_push_requires_merge_intent_for_primary_and_consumes_it() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let remote_dir = tempfile::tempdir()?;
    let remote = remote_dir.path().join("remote.git");
    Command::new("git")
        .args(["init", "--bare"])
        .arg(&remote)
        .output()?;
    repo.git_os(["remote", "add", "origin"], [&remote])?;

    let install = repo.coven(["hooks", "install"])?;
    assert_success("hooks install", &install);

    let blocked = repo.git_output(["push", "origin", "main"], [])?;
    assert_failure("push main without intent", &blocked);
    assert_stderr_contains("push main without intent", &blocked, "MERGE_INTENT");

    fs::write(
        repo.git_common_dir()?.join("MERGE_INTENT"),
        "Enchant merge to main.",
    )?;
    let allowed = repo.git_output(["push", "origin", "main"], [])?;
    assert_success("push main with intent", &allowed);
    assert!(
        !repo.git_common_dir()?.join("MERGE_INTENT").exists(),
        "successful protected push should consume MERGE_INTENT"
    );
    Ok(())
}

#[test]
fn issue_claim_generations_and_foreign_lock() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let issue = "issue-42";
    let run = |action| repo.coven(["claim", action, issue]);
    assert_success("acquire", &run("acquire")?);
    let epoch = repo.claim_field(issue, "generation")?;
    let lock = repo.git_common_dir()?.join("task-worktree-allocation.lock");
    fs::create_dir(&lock)?;
    for action in ["acquire", "heartbeat", "release"] {
        let blocked = run(action)?;
        assert_failure(action, &blocked);
        assert_stderr_contains(action, &blocked, "allocation lock");
        assert!(lock.is_dir());
    }
    fs::remove_dir(&lock)?;
    for action in ["heartbeat", "acquire"] {
        assert_success(action, &run(action)?);
        assert_eq!(repo.claim_field(issue, "generation")?, epoch);
    }
    assert_failure("alias", &repo.coven(["claim", "release", "issue/42"])?);
    assert_success("release", &run("release")?);
    assert_success("reacquire", &run("acquire")?);
    assert_ne!(repo.claim_field(issue, "generation")?, epoch);
    let path = repo.claim_path(issue)?;
    let duplicate = format!("{}generation={epoch}\n", fs::read_to_string(&path)?);
    fs::write(&path, &duplicate)?;
    assert_failure("ambiguous", &run("release")?);
    assert_eq!(fs::read_to_string(path)?, duplicate);
    Ok(())
}

#[test]
fn issue_release_requires_the_complete_approved_set() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let task = repo.add_worktree("builder", "fix/build")?;
    let env = [("COVEN_AGENT_ID", "builder")];
    let claim = |action| repo.coven_in_with_env(&task, ["claim", action, "issue-42"], env);
    assert_success("claim", &claim("acquire")?);
    let tool = |args: &[&str]| {
        Command::new("python3")
            .arg("-B")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../scripts/task-worktree.py"
            ))
            .args(args)
            .env("COVEN_AGENT_ID", "builder")
            .env("HOME", repo._temp.path())
            .current_dir(&task)
            .output()
    };
    let root = repo._temp.path().canonicalize()?;
    let mut records = Vec::new();
    for name in ["alpha", "beta"] {
        let target = root.join(name);
        fs::create_dir(&target)?;
        fs::write(target.join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n")?;
        fs::write(target.join("keep"), "preserve")?;
        let path = target.to_str().unwrap();
        assert_success(
            "register",
            &tool(&[
                "build-register",
                "--issue",
                "42",
                "--session",
                name,
                "--familiar",
                "test",
                "--path",
                path,
            ])?,
        );
        fs::rename(&target, root.join(format!("{name}-held")))?;
        let report = tool(&["build-report", "--session", name])?;
        assert_success("report", &report);
        let row: serde_json::Value = serde_json::from_slice(&report.stdout)?;
        let digest = row["rows"][0]["digest"].as_str().unwrap();
        let params = [
            "--issue",
            "42",
            "--session",
            name,
            "--path",
            path,
            "--digest",
            digest,
            "--apply",
        ];
        let blocked = claim("release")?;
        assert_failure("outstanding registration", &blocked);
        assert_stderr_contains("preflight", &blocked, "unresolved builds");
        assert!(repo.claim_path("issue-42")?.exists());
        assert_success(
            "approve",
            &tool(&[&["build-approve"][..], &params].concat())?,
        );
        records.push((name, target.clone(), digest.to_owned()));
    }
    fs::create_dir(task.join("target"))?;
    assert_failure("unknown target", &claim("release")?);
    fs::remove_dir(task.join("target"))?;
    let id = repo.claim_field("issue-42", "generation")?;
    assert_success("approved release", &claim("release")?);
    let receipt = repo
        .git_common_dir()?
        .join("task-builds")
        .join(format!("{id}.release"));
    assert_eq!(fs::metadata(&receipt)?.permissions().mode() & 0o777, 0o400);
    let proof: serde_json::Value = serde_json::from_slice(&fs::read(receipt)?)?;
    assert_eq!(proof["approvals"].as_object().unwrap().len(), 2);
    for (name, target, digest) in records {
        let args = [
            "build-reconcile",
            "--issue",
            "42",
            "--session",
            name,
            "--path",
            target.to_str().unwrap(),
            "--digest",
            &digest,
            "--apply",
        ];
        assert_success("reconcile", &tool(&args)?);
        assert_failure("replay", &tool(&args)?);
        assert_eq!(
            fs::read_to_string(root.join(format!("{name}-held/keep")))?,
            "preserve"
        );
    }
    Ok(())
}

struct TestRepo {
    _temp: tempfile::TempDir,
    path: PathBuf,
}

impl TestRepo {
    fn new() -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("project");
        fs::create_dir(&path)?;
        let repo = Self { _temp: temp, path };
        repo.git(["init", "--initial-branch=main"])?;
        repo.git(["config", "user.email", "coven@example.test"])?;
        repo.git(["config", "user.name", "Coven Test"])?;
        fs::write(repo.path.join("main.txt"), "initial\n")?;
        repo.git(["add", "main.txt"])?;
        repo.git(["commit", "-m", "initial"])?;
        Ok(repo)
    }

    fn coven<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<Output> {
        self.coven_with_env(args, [])
    }

    fn coven_with_env<const N: usize, const M: usize>(
        &self,
        args: [&str; N],
        env: [(&str, &str); M],
    ) -> anyhow::Result<Output> {
        self.coven_in_with_env(&self.path, args, env)
    }

    fn coven_in_with_env<const N: usize, const M: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
        env: [(&str, &str); M],
    ) -> anyhow::Result<Output> {
        let mut command = Command::new(coven_bin());
        command
            .args(args)
            .current_dir(cwd)
            .env("COVEN_HOME", self.path.join(".coven-home"))
            .env_remove("COVEN_AGENT_ID")
            .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
            .env_remove("COVEN_ALLOW_PRIMARY_COMMIT");
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().map_err(Into::into)
    }

    fn add_worktree(&self, name: &str, branch: &str) -> anyhow::Result<PathBuf> {
        let path = self._temp.path().join(name);
        let output = self.git_os(["worktree", "add", "-b", branch], [&path])?;
        assert_success("git worktree add", &output);
        Ok(path)
    }

    fn git<const N: usize>(&self, args: [&str; N]) -> anyhow::Result<String> {
        self.git_in(&self.path, args)
    }

    fn git_in<const N: usize>(&self, cwd: &Path, args: [&str; N]) -> anyhow::Result<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
            .output()?;
        assert_success("git", &output);
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn git_os<const N: usize, const M: usize>(
        &self,
        args: [&str; N],
        os_args: [&Path; M],
    ) -> anyhow::Result<Output> {
        let mut command = Command::new("git");
        command
            .args(args)
            .args(os_args)
            .current_dir(&self.path)
            .env_remove("COVEN_MAINTENANCE_PARTICIPANT");
        command.output().map_err(Into::into)
    }

    fn git_output<const N: usize, const M: usize>(
        &self,
        args: [&str; N],
        env: [(&str, &str); M],
    ) -> anyhow::Result<Output> {
        let mut command = Command::new("git");
        command
            .args(args)
            .current_dir(&self.path)
            .env_remove("COVEN_AGENT_ID")
            .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
            .env_remove("COVEN_ALLOW_PRIMARY_COMMIT");
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().map_err(Into::into)
    }

    fn claims_dir(&self) -> anyhow::Result<PathBuf> {
        Ok(self.git_common_dir()?.join("agent-claims"))
    }

    fn claim_path(&self, branch: &str) -> anyhow::Result<PathBuf> {
        let slug: String = branch
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                    ch
                } else {
                    '-'
                }
            })
            .collect();
        Ok(self.claims_dir()?.join(slug.trim_matches('-')))
    }

    fn claim_field(&self, branch: &str, key: &str) -> anyhow::Result<String> {
        let path = self.claim_path(branch)?;
        let contents = fs::read_to_string(&path)
            .map_err(|err| anyhow::anyhow!("reading {}: {err}", path.display()))?;
        contents
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("no {key} in {}:\n{contents}", path.display()))
    }

    /// Release one prepared worker per agent through a shared start barrier,
    /// then collect every outcome before evaluating the race.
    fn race_acquire<'a, const M: usize>(
        &self,
        branch: &str,
        agents: &[&'a str],
        env: [(&str, &str); M],
    ) -> anyhow::Result<Vec<(&'a str, Output)>> {
        race_acquire_with_start_barrier(&self.path, branch, agents, env)
    }

    fn git_common_dir(&self) -> anyhow::Result<PathBuf> {
        Ok(self.path.join(self.git(["rev-parse", "--git-common-dir"])?))
    }
}

fn coven_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_coven"))
}

fn race_acquire_with_start_barrier<'a, const M: usize>(
    repo_path: &Path,
    branch: &str,
    agents: &[&'a str],
    env: [(&str, &str); M],
) -> anyhow::Result<Vec<(&'a str, Output)>> {
    use std::sync::{mpsc, Arc, Barrier};

    let start = Arc::new(Barrier::new(agents.len() + 1));
    let (outcome_tx, outcome_rx) = mpsc::channel();
    let mut outcomes = std::thread::scope(|scope| -> anyhow::Result<Vec<(usize, Output)>> {
        for (index, agent) in agents.iter().enumerate() {
            let start = Arc::clone(&start);
            let outcome_tx = outcome_tx.clone();
            scope.spawn(move || {
                let mut command = Command::new(coven_bin());
                command
                    .args(["claim", "acquire", branch])
                    .current_dir(repo_path)
                    .env("COVEN_HOME", repo_path.join(".coven-home"))
                    .env("COVEN_AGENT_ID", agent)
                    .env_remove("COVEN_MAINTENANCE_PARTICIPANT")
                    .env_remove("COVEN_ALLOW_PRIMARY_COMMIT")
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                for (key, value) in env {
                    command.env(key, value);
                }
                start.wait();
                let _ = outcome_tx.send((index, command.output()));
            });
        }
        drop(outcome_tx);
        start.wait();

        let mut outcomes = Vec::with_capacity(agents.len());
        for _ in agents {
            let (index, output) = outcome_rx.recv()?;
            outcomes.push((index, output?));
        }
        Ok(outcomes)
    })?;
    outcomes.sort_by_key(|(index, _)| *index);
    Ok(outcomes
        .into_iter()
        .map(|(index, output)| (agents[index], output))
        .collect())
}

fn assert_success(label: &str, output: &Output) {
    assert!(
        output.status.success(),
        "{label} failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure(label: &str, output: &Output) {
    assert!(
        !output.status.success(),
        "{label} unexpectedly succeeded\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_stdout_contains(label: &str, output: &Output, needle: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(needle),
        "{label} stdout did not contain {needle:?}\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_stderr_contains(label: &str, output: &Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "{label} stderr did not contain {needle:?}\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn maintenance_evidence_is_discoverable_by_the_lifecycle_consumer() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let output = repo.coven(["maintenance", "--help"])?;
    assert_success("maintenance help", &output);
    let help = String::from_utf8(output.stdout)?;
    assert!(
        help.lines()
            .any(|line| line.split_whitespace().next() == Some("evidence")),
        "maintenance help must advertise the scoped evidence producer: {help}"
    );
    Ok(())
}

#[test]
fn maintenance_evidence_rejects_foreign_repository_before_reading_sessions() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    repo.git_in(
        &repo.path,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/example/actual.git",
        ],
    )?;
    let head = repo.git_in(&repo.path, ["rev-parse", "HEAD"])?;
    let branch = repo.git_in(&repo.path, ["branch", "--show-current"])?;
    let output = repo.coven([
        "maintenance",
        "evidence",
        "--repository",
        "example/foreign",
        "--worktree",
        repo.path.to_str().unwrap(),
        "--branch",
        branch.trim(),
        "--head",
        head.trim(),
        "--json",
    ])?;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("repository does not match"));
    Ok(())
}

#[test]
fn maintenance_evidence_projects_only_the_requested_worktrees_sessions() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    repo.git_in(
        &repo.path,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/example/actual.git",
        ],
    )?;
    let root = repo.path.canonicalize()?;
    let sibling = root.with_file_name("project-other");
    repo.git_in(
        &root,
        ["worktree", "add", "-b", "other", sibling.to_str().unwrap()],
    )?;
    let nested = root.join("nested");
    fs::create_dir(&nested)?;
    repo.git_in(&nested, ["init"])?;
    let sub = root.join("src");
    fs::create_dir(&sub)?;
    let home = root.join(".coven-home");
    fs::create_dir(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    let db_path = home.join("coven.sqlite3");
    let db = rusqlite::Connection::open(&db_path)?;
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))?;
    db.execute_batch("CREATE TABLE sessions(id TEXT, project_root TEXT, status TEXT, title TEXT)")?;
    for (path, id) in [
        (&root, "local"),
        (&sub, "child"),
        (&sibling, "foreign-sibling"),
        (&nested, "foreign-repo"),
    ] {
        db.execute(
            "INSERT INTO sessions VALUES (?1, ?2, 'running', 'private-title')",
            [id, path.to_str().unwrap()],
        )?;
    }
    drop(db);
    let acquired = repo.coven(["claim", "acquire", "main"])?;
    assert_success("claim candidate branch", &acquired);
    fs::create_dir(root.join(".claude"))?;
    fs::write(
        root.join(".claude/claims.json"),
        r#"{"private-surface-owner":{"surfaces":["private-surface-name"]}}"#,
    )?;
    let head = repo.git_in(&root, ["rev-parse", "HEAD"])?;
    let bin = repo._temp.path().join("fixture-bin");
    fs::create_dir(&bin)?;
    let gh = bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$*" in
    *"GET user") echo '{"id":100}' ;;
    *search/issues*) echo '{"incomplete_results":false,"total_count":1,"items":[{"number":7,"pull_request":{},"repository_url":"https://api.github.com/repos/example/foreign-base"}]}' ;;
    *repos/example/foreign-base/pulls/7*) printf '{"number":7,"state":"closed","draft":true,"head":{"sha":"%s","ref":"main","repo":{"full_name":"example/actual"}},"base":{"sha":"%s","ref":"main","repo":{"full_name":"example/foreign-base"}},"merged_at":null}\n' "$FIXTURE_HEAD" "$FIXTURE_HEAD" ;;
    *commits/*/pulls*) echo '[]' ;;
    *) exit 1 ;;
esac
"#,
    )?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755))?;
    let lsof = bin.join("lsof");
    fs::write(
        &lsof,
        r#"#!/bin/sh
printf 'p42\000\nfcwd\000n%s\000\n' "$FIXTURE_ROOT"
"#,
    )?;
    fs::set_permissions(&lsof, fs::Permissions::from_mode(0o755))?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    let probe = || {
        repo.coven_with_env(
            [
                "maintenance",
                "evidence",
                "--repository",
                "example/actual",
                "--worktree",
                root.to_str().unwrap(),
                "--branch",
                "main",
                "--head",
                head.trim(),
                "--json",
            ],
            [
                ("PATH", path.as_str()),
                ("FIXTURE_HEAD", head.trim()),
                ("FIXTURE_ROOT", root.to_str().unwrap()),
            ],
        )
    };
    let result = probe()?;
    assert_success("scoped maintenance evidence", &result);
    let json: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(json["headSearch"]["total_count"], 1);
    assert_eq!(json["headSearch"]["pullRequests"][0]["draft"], true);
    assert_eq!(
        json["headSearch"]["pullRequests"][0]["base"]["repo"]["full_name"],
        "example/foreign-base"
    );
    assert_eq!(json["associations"][0]["complete"], true);
    assert!(json["runtime"]["processRecordsObserved"].as_u64().unwrap() > 0);
    assert!(!json["runtime"]["processes"].as_array().unwrap().is_empty());
    let claims = json["runtime"]["claims"].as_array().unwrap();
    assert_eq!(json["runtime"]["surfaceClaims"]["occupied"], true);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0]["branch"], "main");
    assert_eq!(claims[0]["state"], "active");
    let sessions = json["runtime"]["sessions"].as_array().unwrap();
    let ids: Vec<_> = sessions.iter().map(|s| s["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["local", "child"]);
    let stdout = String::from_utf8(result.stdout)?;
    assert!(
        !stdout.contains("foreign-sibling")
            && !stdout.contains("foreign-repo")
            && !stdout.contains("private-title")
            && !stdout.contains("private-surface")
    );
    let db = rusqlite::Connection::open(&db_path)?;
    db.execute(
        "INSERT INTO sessions VALUES ('case-private', ?1, 'running', 'private-title')",
        [root.to_str().unwrap().to_ascii_uppercase()],
    )?;
    let aliased = probe()?;
    assert_success("case alias refusal", &aliased);
    let report: serde_json::Value = serde_json::from_slice(&aliased.stdout)?;
    assert!(report["runtime"]["missingSources"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("sessions")));
    assert!(report["runtime"]["sessions"].as_array().unwrap().is_empty());
    Ok(())
}

#[test]
fn maintenance_evidence_refuses_a_head_change_during_collection() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    let root = repo.path.canonicalize()?;
    repo.git_in(
        &root,
        [
            "remote",
            "add",
            "origin",
            "https://github.com/example/actual.git",
        ],
    )?;
    let head = repo.git_in(&root, ["rev-parse", "HEAD"])?;
    let bin = repo._temp.path().join("fixture-bin");
    fs::create_dir(&bin)?;
    let gh = bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$*" in
    *"GET user") git -c commit.gpgsign=false commit --allow-empty -qm advanced && echo '{"id":100}' ;;
    *search/issues*) echo '{"total_count":0,"incomplete_results":false,"items":[]}' ;;
    *) echo '[]' ;;
esac
"#,
    )?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755))?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    let result = repo.coven_with_env(
        [
            "maintenance",
            "evidence",
            "--repository",
            "example/actual",
            "--worktree",
            root.to_str().unwrap(),
            "--branch",
            "main",
            "--head",
            head.trim(),
            "--json",
        ],
        [("PATH", path.as_str())],
    )?;
    assert_ne!(repo.git_in(&root, ["rev-parse", "HEAD"])?, head);
    assert!(String::from_utf8_lossy(&result.stderr)
        .contains("worktree changed during evidence collection"));
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    Ok(())
}

#[test]
fn maintenance_absence_checks_ref_and_registration_around_collection() -> anyhow::Result<()> {
    let repo = TestRepo::new()?;
    repo.git([
        "remote",
        "add",
        "origin",
        "https://github.com/example/actual.git",
    ])?;
    let root = repo.path.canonicalize()?;
    let target = root.join(".worktrees/unit");
    let former = target.to_str().unwrap();
    repo.git(["worktree", "add", "-b", "topic", former])?;
    let head = repo.git(["rev-parse", "HEAD"])?;
    let bin = root.join("bin");
    fs::create_dir(&bin)?;
    let gh = bin.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$*" in
 *"GET user")
 case "$CHANGE" in
  path) mkdir "$FORMER";;
  branch) git branch -m topic moved;;
 esac
 echo '{"id":1}';;
 *search/issues*) echo '{"total_count":1,"items":[{"number":8,"pull_request":{},"repository_url":"https://api.github.com/repos/example/base"}],"incomplete_results":false}';;
 *repos/example/base/pulls/8*) printf '{"number":8,"state":"open","draft":false,"head":{"sha":"%s","ref":"different","repo":{"full_name":"fork/source"}},"base":{"sha":"%s","ref":"main","repo":{"full_name":"example/base"}},"merged_at":null}' "$TIP" "$TIP";;
 *) echo '[]';;
esac
"#,
    )?;
    fs::set_permissions(&gh, fs::Permissions::from_mode(0o755))?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    let home = root.join(".coven-home");
    fs::create_dir_all(&home)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    let store = home.join("coven.sqlite3");
    let db = rusqlite::Connection::open(&store)?;
    fs::set_permissions(&store, fs::Permissions::from_mode(0o600))?;
    db.execute_batch("CREATE TABLE sessions(id TEXT,project_root TEXT,status TEXT)")?;
    let probe = |change: &str, deleted: bool| {
        let mut cmd = Command::new(coven_bin());
        cmd.current_dir(&root)
            .env("COVEN_HOME", &home)
            .env("PATH", &path)
            .env("FORMER", former)
            .env("TIP", head.trim())
            .env("CHANGE", change)
            .args([
                "maintenance",
                "evidence",
                "--repository",
                "example/actual",
                "--worktree",
                former,
                "--branch",
                "topic",
                "--head",
                head.trim(),
                "--transaction",
                &"a".repeat(64),
                "--absent-head",
                head.trim(),
                "--json",
            ]);
        if deleted {
            cmd.arg("--branch-deleted");
        }
        cmd.output()
    };
    let refused = |out: Output| {
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
    };
    refused(probe("", false)?);
    fs::rename(&target, root.join("parked"))?;
    refused(probe("", false)?);
    fs::rename(root.join("parked"), &target)?;
    repo.git(["worktree", "remove", former])?;
    std::os::unix::fs::symlink("missing", &target)?;
    refused(probe("", false)?);
    fs::remove_file(&target)?;
    let out = probe("", false)?;
    assert_success("branch-only evidence", &out);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        json["headSearch"]["pullRequests"][0]["head"]["repo"]["full_name"],
        "fork/source"
    );
    assert_eq!(json["scope"]["absence"]["absentHead"], head.trim());
    assert_eq!(json["scope"]["absence"]["transaction"], "a".repeat(64));
    assert_eq!(json["scope"]["absence"]["branchDeleted"], false);
    assert_eq!(json["runtime"]["sessions"], serde_json::json!([]));
    assert!(!json["runtime"]["missingSources"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("sessions")));
    db.execute(
        "INSERT INTO sessions VALUES ('private',?1,'running')",
        [former],
    )?;
    let busy = probe("", false)?;
    assert_success("report incomplete session coverage", &busy);
    let json: serde_json::Value = serde_json::from_slice(&busy.stdout)?;
    assert!(json["runtime"]["missingSources"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("sessions")));
    assert!(!String::from_utf8_lossy(&busy.stdout).contains("\"private\""));
    refused(probe("", true)?);
    refused(probe("path", false)?);
    fs::remove_dir(&target)?;
    refused(probe("branch", false)?);
    refused(probe("", false)?);
    assert_success("deleted ref evidence", &probe("", true)?);
    repo.git(["symbolic-ref", "refs/heads/topic", "refs/heads/main"])?;
    refused(probe("", false)?);
    Ok(())
}
