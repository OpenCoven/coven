//! End-to-end tests for `coven run ... --stream-json`.
//!
//! These tests are `#[ignore]` by default because they shell out to the
//! built `coven` binary. Run them explicitly with:
//!
//!   cargo test -p coven-cli --test stream_json_integration -- --ignored
//!
//! The `--detach` path lets us exercise the framing without requiring codex
//! or claude to be installed: we synthesize `system.init` + `user` + `result`
//! around a session that never actually launches a harness.

#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

use std::process::{Command, Stdio};

/// Regression test for #307: with a non-claude harness that spews raw PTY
/// noise (ANSI escapes, carriage-return progress lines, partial/broken
/// JSON), every line the CLI writes to stdout in `--stream-json` mode must
/// still parse as JSON. The noise is captured off the PTY and wrapped in
/// `output` events instead of interleaving with the frames.
///
/// Unlike its `#[ignore]`d siblings above, this test is hermetic (fake
/// harness on PATH, temp `COVEN_HOME`, temp project cwd) and runs by
/// default, matching the smoke-test conventions.
#[cfg(unix)]
#[test]
fn stream_json_stdout_stays_jsonl_when_harness_spews_pty_noise() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");

    // A manifest-backed external adapter that behaves like a TUI-ish harness
    // on a PTY: colored
    // banner, carriage-return progress updates, a partial line that looks
    // like broken JSON, then a completion marker. Before #307 all of this
    // leaked raw onto stdout between the JSONL frames.
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_harness = fake_bin.join("fake-pty");
    fs::write(
        &fake_harness,
        "#!/bin/sh\n\
         printf '\\033[1;32mfake pty banner\\033[0m\\n'\n\
         printf 'progress 1/2\\rprogress 2/2\\n'\n\
         printf '{\"not\":\"terminated'\n\
         printf '\\nfake pty noise complete\\n'\n",
    )
    .expect("failed to write fake PTY harness");
    let mut permissions = fs::metadata(&fake_harness)
        .expect("failed to stat fake PTY harness")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_harness, permissions).expect("failed to chmod fake PTY harness");
    let manifest = temp_dir.path().join("adapters.json");
    fs::write(
        &manifest,
        r#"{
  "adapters": [{
    "id": "fakepty",
    "label": "Fake PTY",
    "executable": "fake-pty",
    "interactive_prompt_prefix_args": [],
    "non_interactive_prompt_prefix_args": [],
    "install_hint": "test fixture",
    "system_prompt_flag": null
  }]
}"#,
    )
    .expect("failed to write external adapter manifest");

    let mut paths = vec![fake_bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");

    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "fakepty", "--stream-json", "--", "ping"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("COVEN_HARNESS_ADAPTER_MANIFEST", &manifest)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        out.status.success(),
        "coven run fakepty --stream-json failed: status={:?} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );

    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        lines.len() >= 3,
        "expected at least system + user + result frames; got {lines:?}",
    );

    // The core #307 contract: EVERY stdout line is valid JSON, no matter
    // what the harness wrote to its PTY.
    let frames: Vec<serde_json::Value> = lines
        .iter()
        .map(|line| {
            serde_json::from_str(line).unwrap_or_else(|error| {
                panic!("stdout line is not valid JSON ({error}): {line:?}\nfull stdout:\n{stdout}")
            })
        })
        .collect();

    assert_eq!(frames[0]["type"], "system");
    assert_eq!(frames[0]["subtype"], "init");
    let session_id = frames[0]["session_id"]
        .as_str()
        .expect("system.init carries a session id")
        .to_string();

    assert_eq!(frames[1]["type"], "user");
    assert_eq!(frames[1]["message"]["content"][0]["text"], "ping");

    let last = frames.last().expect("at least one frame");
    assert_eq!(last["type"], "result");
    assert_eq!(last["subtype"], "success");
    assert_eq!(last["is_error"], false);

    // The PTY noise is not dropped: it rides inside `output` frames, raw
    // text preserved (ANSI escapes and the broken-JSON fragment included),
    // tagged with the session id.
    let output_text: String = frames
        .iter()
        .filter(|frame| frame["type"] == "output")
        .map(|frame| {
            assert_eq!(
                frame["session_id"], *session_id,
                "output frames carry the session id: {frame}"
            );
            frame["text"]
                .as_str()
                .expect("output frames carry raw text")
                .to_string()
        })
        .collect();
    assert!(
        output_text.contains("fake pty banner"),
        "captured PTY output should include the harness banner; got {output_text:?}",
    );
    assert!(
        output_text.contains("\u{1b}["),
        "ANSI escapes are preserved verbatim inside output frames; got {output_text:?}",
    );
    assert!(
        output_text.contains("{\"not\":\"terminated"),
        "broken-JSON PTY noise must ride inside output frames, not the stream; got {output_text:?}",
    );
    assert!(
        output_text.contains("fake pty noise complete"),
        "captured PTY output should include the completion marker; got {output_text:?}",
    );
}

#[cfg(unix)]
#[test]
fn codex_json_stream_resumes_with_a_sibling_and_preserves_terminal_evidence() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_codex = fake_bin.join("codex");
    fs::write(
        &fake_codex,
        r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
        thread_id=thread-unix-123
        case " $* " in
          *" resume "*) thread_id=thread-unix-456 ;;
        esac
        printf '%s\n' "{\"type\":\"thread.started\",\"thread_id\":\"$thread_id\"}"
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item-1","type":"agent_message","text":"reply for stream client"}}'
printf '%s\n' '{"type":"turn.completed"}'
"#,
    )
    .expect("failed to write fake codex");
    let mut permissions = fs::metadata(&fake_codex)
        .expect("failed to stat fake codex")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).expect("failed to chmod fake codex");

    let mut paths = vec![fake_bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            // Both values look like argv syntax. The Codex bridge must still
            // put its own flag after the real exec subcommand.
            "--model",
            "openai/exec",
            "--",
            "--json",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        out.status.success(),
        "coven run codex --stream-json failed: status={:?} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    assert_eq!(frames[0]["type"], "system");
    assert_eq!(frames[1]["type"], "user");
    assert_eq!(frames[1]["message"]["content"][0]["text"], "--json");
    let assistant = frames
        .iter()
        .find(|frame| frame["type"] == "assistant")
        .expect("Codex reply must be normalized to an assistant frame");
    assert_eq!(
        assistant["message"]["content"][0]["text"],
        "reply for stream client"
    );
    let result = frames.last().expect("result should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["harness_session_id"], "thread-unix-123");
    assert!(
        !frames.iter().any(|frame| frame["type"] == "output"),
        "native Codex JSON must not be rewrapped as raw output"
    );
    assert_eq!(
        fs::read_to_string(project_root.join("args.txt")).expect("fake codex should record argv"),
        "--model\nexec\nexec\n--json\n--skip-git-repo-check\n--color\nnever\n--\n--json\n",
        "Codex must put its JSON option after the real exec subcommand"
    );

    let old_id = frames[0]["session_id"]
        .as_str()
        .expect("system.init carries the old ledger id")
        .to_string();
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    conn.execute(
        "UPDATE sessions SET archived_at = ?2, updated_at = ?2 WHERE id = ?1",
        rusqlite::params![old_id, "2026-08-03T20:00:00Z"],
    )
    .expect("failed to archive old fixture row");
    let read_evidence = |id: &str| {
        conn.query_row(
            "SELECT status, exit_code, archived_at, created_at, updated_at, conversation_id
             FROM sessions WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i32>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )
        .expect("session evidence should be readable")
    };
    let old_evidence = read_evidence(&old_id);

    let resumed = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--continue",
            &old_id,
            "--",
            "follow-up",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn resumed coven binary");
    assert!(
        resumed.status.success(),
        "resumed Coven run failed: status={:?} stdout={} stderr={}",
        resumed.status,
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr),
    );
    let resumed_frames: Vec<serde_json::Value> = String::from_utf8(resumed.stdout)
        .expect("stdout not utf-8")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let sibling_id = resumed_frames[0]["session_id"]
        .as_str()
        .expect("resumed system.init carries a ledger id");
    assert_ne!(sibling_id, old_id, "continuation must use a fresh row");
    assert_eq!(
        resumed_frames.last().expect("result frame")["session_id"],
        sibling_id,
        "init and result must identify the sibling row"
    );
    assert_eq!(
        read_evidence(&old_id),
        old_evidence,
        "continuation must not rewrite terminal or archive evidence"
    );
    let sibling_evidence = read_evidence(sibling_id);
    assert_eq!(sibling_evidence.0, "completed");
    assert_eq!(sibling_evidence.1, Some(0));
    assert_eq!(sibling_evidence.2, None, "the sibling starts unarchived");
    assert_eq!(
        sibling_evidence.5.as_deref(),
        Some("thread-unix-123"),
        "the sibling shares the stable conversation group"
    );
    assert!(
        fs::read_to_string(project_root.join("args.txt"))
            .expect("fake codex should record resumed argv")
            .contains("resume\nthread-unix-123\n"),
        "Codex must resume its native thread id"
    );

    let missing = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--continue",
            "missing-session",
            "--",
            "follow-up",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .expect("failed to run unknown-target check");
    assert!(!missing.status.success(), "unknown continuation must fail");
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("not found in local store"),
        "unexpected unknown-target error: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

/// Gap (1) from the Psyche O1.1 conformance plan (#641): the existing
/// continuation e2e above resumes by passing the LEDGER row id to `--continue`.
/// That path resolves through `store::get_session`. But `coven run --continue`
/// also accepts the STABLE conversation key (the harness `conversation_id`,
/// e.g. the Codex `thread_id`) and falls back to
/// `store::get_latest_session_by_conversation_id` when the argument is not a
/// ledger row id. This test drives that second, previously-uncovered e2e
/// branch: it seeds a first turn, then resumes using the conversation key
/// `thread-unix-123` (never a `sessions.id`). It asserts sibling correlation
/// (fresh row, shared `conversation_id`) plus the native harness resume argv
/// (`resume\n<thread>`), matching the ledger-id case.
#[cfg(unix)]
#[test]
fn codex_json_stream_continues_by_stable_conversation_key() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_codex = fake_bin.join("codex");
    fs::write(
        &fake_codex,
        r#"#!/bin/sh
printf '%s\n' "$@" > args.txt
        thread_id=thread-unix-123
        case " $* " in
          *" resume "*) thread_id=thread-unix-456 ;;
        esac
        printf '%s\n' "{\"type\":\"thread.started\",\"thread_id\":\"$thread_id\"}"
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item-1","type":"agent_message","text":"reply for stream client"}}'
printf '%s\n' '{"type":"turn.completed"}'
"#,
    )
    .expect("failed to write fake codex");
    let mut permissions = fs::metadata(&fake_codex)
        .expect("failed to stat fake codex")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).expect("failed to chmod fake codex");

    let mut paths = vec![fake_bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");

    // First turn: establishes a ledger row whose stable conversation key is the
    // Codex thread id `thread-unix-123`.
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--stream-json", "--", "first"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");
    assert!(
        out.status.success(),
        "initial coven run failed: status={:?} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let first_frames: Vec<serde_json::Value> = String::from_utf8(out.stdout)
        .expect("stdout not utf-8")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let old_id = first_frames[0]["session_id"]
        .as_str()
        .expect("system.init carries the old ledger id")
        .to_string();

    // Sanity: the seeded row's stable conversation key is the Codex thread id,
    // and it is a *different* value than the ledger row id. Resuming by the
    // conversation key therefore cannot resolve via `store::get_session`.
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    let seeded_conversation_id: Option<String> = conn
        .query_row(
            "SELECT conversation_id FROM sessions WHERE id = ?1",
            [&old_id],
            |row| row.get(0),
        )
        .expect("seeded session must be readable");
    assert_eq!(
        seeded_conversation_id.as_deref(),
        Some("thread-unix-123"),
        "the first turn must persist the stable conversation key"
    );
    assert_ne!(
        old_id, "thread-unix-123",
        "the stable conversation key must not collide with the ledger row id"
    );

    let read_evidence = |id: &str| {
        conn.query_row(
            "SELECT status, exit_code, archived_at, conversation_id
             FROM sessions WHERE id = ?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<i32>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .expect("session evidence should be readable")
    };
    let old_evidence = read_evidence(&old_id);

    // Resume by STABLE CONVERSATION KEY (not the ledger id). This drives the
    // `get_latest_session_by_conversation_id` fallback branch end-to-end.
    let resumed = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--continue",
            "thread-unix-123",
            "--",
            "follow-up",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn resumed coven binary");
    assert!(
        resumed.status.success(),
        "conversation-key continuation failed: status={:?} stdout={} stderr={}",
        resumed.status,
        String::from_utf8_lossy(&resumed.stdout),
        String::from_utf8_lossy(&resumed.stderr),
    );
    let resumed_frames: Vec<serde_json::Value> = String::from_utf8(resumed.stdout)
        .expect("stdout not utf-8")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let sibling_id = resumed_frames[0]["session_id"]
        .as_str()
        .expect("resumed system.init carries a ledger id");
    assert_ne!(
        sibling_id, old_id,
        "conversation-key continuation must use a fresh row"
    );
    assert_eq!(
        resumed_frames.last().expect("result frame")["session_id"],
        sibling_id,
        "init and result must identify the sibling row"
    );

    // The prior turn's terminal/archive evidence must be untouched.
    assert_eq!(
        read_evidence(&old_id),
        old_evidence,
        "conversation-key continuation must not rewrite the source row"
    );

    // Sibling correlation: fresh row sharing the same stable conversation group.
    let sibling_evidence = read_evidence(sibling_id);
    assert_eq!(sibling_evidence.0, "completed");
    assert_eq!(sibling_evidence.1, Some(0));
    assert_eq!(sibling_evidence.2, None, "the sibling starts unarchived");
    assert_eq!(
        sibling_evidence.3.as_deref(),
        Some("thread-unix-123"),
        "the sibling shares the stable conversation group"
    );

    // Native harness resume argv: Codex must be told to resume its native
    // thread id, proving the fallback resolved the same conversation group.
    assert!(
        fs::read_to_string(project_root.join("args.txt"))
            .expect("fake codex should record resumed argv")
            .contains("resume\nthread-unix-123\n"),
        "Codex must resume its native thread id via the conversation-key path"
    );
}

/// A Codex protocol failure is a failed Coven run even when the Codex wrapper
/// exits 0. The terminal CLI status and persisted ledger must agree so clients
/// never see a failed turn recorded as a successful process exit.
#[cfg(unix)]
#[test]
fn codex_json_turn_failure_with_zero_exit_marks_ledger_failed() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_codex = fake_bin.join("codex");
    fs::write(
        &fake_codex,
        r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"thread-failed-zero"}'
printf '%s\n' '{"type":"turn.failed","error":{"message":"fixture turn failure"}}'
exit 0
"#,
    )
    .expect("failed to write fake codex");
    let mut permissions = fs::metadata(&fake_codex)
        .expect("failed to stat fake codex")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).expect("failed to chmod fake codex");

    let mut paths = vec![fake_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }

    let path = std::env::join_paths(paths).expect("test PATH should be joinable");
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--stream-json", "--", "fail once"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        !out.status.success(),
        "protocol failure must return non-zero: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let result = frames.last().expect("result frame should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["is_error"], true);
    assert_eq!(result["error"], "fixture turn failure");

    let session_id = frames[0]["session_id"]
        .as_str()
        .expect("system frame carries stable Coven id");
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    let (status, exit_code): (String, Option<i32>) = conn
        .query_row(
            "SELECT status, exit_code FROM sessions WHERE id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("failed session should remain in the ledger");
    assert_eq!(status, "failed");
    assert_eq!(exit_code, Some(1));
}

#[cfg(unix)]
#[test]
fn continuation_selects_and_accepts_only_the_requested_harness() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_codex = fake_bin.join("codex");
    fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").expect("failed to write fake codex");
    let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();

    let seed = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--detach", "--", "seed"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(seed.status.success());
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3")).unwrap();
    let source_id: String = conn
        .query_row("SELECT id FROM sessions LIMIT 1", [], |row| row.get(0))
        .unwrap();
    conn.execute(
        "INSERT INTO sessions (
             id, project_root, harness, title, status, created_at, updated_at
         ) VALUES (
             'newer-claude', ?1, 'claude', 'newer', 'completed',
             '9999-01-01T00:00:00Z', '9999-01-01T00:00:00Z'
         )",
        [project_root.to_string_lossy().as_ref()],
    )
    .unwrap();
    drop(conn);

    let automatic = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--continue", "--", "automatic"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(
        automatic.status.success(),
        "automatic continuation failed: {}",
        String::from_utf8_lossy(&automatic.stderr)
    );
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3")).unwrap();
    let automatic_group: String = conn
        .query_row(
            "SELECT conversation_id FROM sessions
             WHERE id NOT IN (?1, 'newer-claude')",
            [&source_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        automatic_group, source_id,
        "automatic continuation must skip the newer other-harness row"
    );
    drop(conn);

    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--continue", "newer-claude", "--", "resume"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("uses harness `claude`") && stderr.contains("requested harness `codex`"),
        "unexpected mismatch error: {stderr}"
    );
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3")).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(count, 3, "mismatch must not create another sibling row");
}

#[cfg(unix)]
#[test]
fn claude_native_stream_uses_the_current_coven_ledger_id() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).unwrap();
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).unwrap();
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_claude = fake_bin.join("claude");
    fs::write(
        &fake_claude,
        r#"#!/bin/sh
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply","session_id":"nested-native"}]},"session_id":"native-claude-id","stop_reason":"end_turn"}'
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&fake_claude).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_claude, permissions).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();

    let first = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "claude", "--stream-json", "--", "first"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(first.status.success());
    let first_frames: Vec<serde_json::Value> = String::from_utf8(first.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let source_id = first_frames[0]["session_id"].as_str().unwrap().to_string();

    let resumed = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "claude",
            "--stream-json",
            "--continue",
            &source_id,
            "--",
            "again",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(resumed.status.success());
    let frames: Vec<serde_json::Value> = String::from_utf8(resumed.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let sibling_id = frames[0]["session_id"].as_str().unwrap();
    assert_ne!(sibling_id, source_id);
    for frame in &frames {
        assert_eq!(frame["session_id"], sibling_id);
    }
    let native = frames
        .iter()
        .find(|frame| frame["type"] == "assistant")
        .unwrap();
    assert_eq!(native["harness_session_id"], "native-claude-id");
    assert_eq!(
        native["message"]["content"][0]["session_id"],
        "nested-native"
    );
}

/// Claude Code reports whether a run really used fast mode (#2324). Coven
/// passes that through, so a client never has to assume the request was met.
/// The field name is Claude Code's; these frames are constructed, not captured.
#[cfg(unix)]
#[test]
fn claude_native_stream_keeps_the_reported_fast_mode_state() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).unwrap();
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_claude = fake_bin.join("claude");
    fs::write(
        &fake_claude,
        r#"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","session_id":"native","fast_mode_state":"on"}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]},"session_id":"native"}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"num_turns":1,"result":"reply","session_id":"native","fast_mode_state":"cooldown"}'
"#,
    )
    .unwrap();
    let mut permissions = fs::metadata(&fake_claude).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_claude, permissions).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "claude", "--stream-json", "--fast-mode", "--", "hi"])
        .current_dir(&project_root)
        .env("COVEN_HOME", temp_dir.path().join("coven-home"))
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let states: Vec<(String, String)> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter_map(|frame| {
            Some((
                frame["type"].as_str()?.to_owned(),
                frame["fast_mode_state"].as_str()?.to_owned(),
            ))
        })
        .collect();
    assert_eq!(
        states,
        [
            ("system".to_owned(), "on".to_owned()),
            ("result".to_owned(), "cooldown".to_owned())
        ]
    );
}

/// #1268: a stream-capable harness that exits non-zero without a `result`
/// frame (coven-code's one-shot `--output-format stream-json` path reports
/// the failure on stderr) must not reach clients as `error: null`, and the
/// session ledger must hold a terminal event that explains the failure.
#[cfg(unix)]
#[test]
fn native_stream_failure_populates_error_and_records_exit_event() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_claude = fake_bin.join("claude");
    fs::write(
        &fake_claude,
        r#"#!/bin/sh
printf '%s\n' '{"type":"text_delta","text":"partial answer","session_id":"native-claude-id"}'
printf '%s\n' '{"type":"error","error":"provider returned 529 overloaded"}' >&2
exit 1
"#,
    )
    .expect("failed to write fake claude");
    let mut permissions = fs::metadata(&fake_claude)
        .expect("failed to stat fake claude")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_claude, permissions).expect("failed to chmod fake claude");
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .expect("test PATH should be joinable");

    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "claude", "--stream-json", "--", "explain yourself"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert_eq!(
        out.status.code(),
        Some(1),
        "harness exit code is relayed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("provider returned 529 overloaded"),
        "harness stderr is still forwarded live: {stderr}"
    );

    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let result = frames.last().expect("result frame should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["subtype"], "error_during_execution");
    assert_eq!(result["is_error"], true);
    let error = result["error"]
        .as_str()
        .expect("a failed result frame carries error text, not null");
    assert!(
        error.starts_with("claude exited with code 1: "),
        "error names the harness and exit code: {error}"
    );
    assert!(
        error.contains("provider returned 529 overloaded"),
        "error carries the stderr tail: {error}"
    );

    let session_id = frames[0]["session_id"]
        .as_str()
        .expect("system frame carries stable Coven id");
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    let (status, exit_code): (String, Option<i32>) = conn
        .query_row(
            "SELECT status, exit_code FROM sessions WHERE id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("failed session should remain in the ledger");
    assert_eq!(status, "failed");
    assert_eq!(exit_code, Some(1));

    let mut statement = conn
        .prepare("SELECT kind, payload_json FROM events WHERE session_id = ?1 ORDER BY rowid")
        .expect("events table is queryable");
    let events: Vec<(String, String)> = statement
        .query_map([session_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .expect("events query runs")
        .collect::<Result<_, _>>()
        .expect("events rows decode");
    assert_eq!(
        events.len(),
        1,
        "the native passthrough records exactly one terminal event: {events:?}"
    );
    assert_eq!(events[0].0, "exit");
    let payload: serde_json::Value =
        serde_json::from_str(&events[0].1).expect("exit payload is JSON");
    assert_eq!(payload["status"], "failed");
    assert_eq!(payload["exitCode"], 1);
    assert_eq!(
        payload["error"], error,
        "ledger and stream agree on the cause"
    );
}

/// Exercise failed native runs with a generous hang guard and file-backed
/// output, so a regression cannot fill the test parent's own capture pipes.
#[cfg(unix)]
fn native_failure_fixture(
    script: &str,
    privacy: Option<&str>,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    native_failure_fixture_with_stderr(script, privacy, false, false)
}

#[cfg(unix)]
fn native_failure_fixture_with_stderr(
    script: &str,
    privacy: Option<&str>,
    undrained: bool,
    close_stdout: bool,
) -> (serde_json::Value, Vec<serde_json::Value>) {
    use std::{
        fs,
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let bin = root.path().join("bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    if let Some(privacy) = privacy {
        fs::write(home.join("privacy.toml"), privacy).unwrap();
    }
    let executable = bin.join("claude");
    fs::write(&executable, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();
    let stdout_path = root.path().join("stdout");
    let stderr_path = root.path().join("stderr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "claude", "--stream-json", "--", "fixture"])
        .current_dir(root.path())
        .env("COVEN_HOME", &home)
        .env("PATH", path)
        .stdin(Stdio::null())
        .stdout(if close_stdout {
            Stdio::piped()
        } else {
            fs::File::create(&stdout_path).unwrap().into()
        })
        .stderr(if undrained {
            Stdio::piped()
        } else {
            fs::File::create(&stderr_path).unwrap().into()
        })
        .spawn_serialized()
        .unwrap();
    if close_stdout {
        use std::io::BufRead;
        let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut init = String::new();
        output.read_line(&mut init).unwrap();
        fs::write(&stdout_path, init).unwrap();
        drop(output);
        // Release the fake harness only after the output consumer is gone.
        fs::write(root.path().join("release-harness"), "ready").unwrap();
    }
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        // Hang guard only; these fixtures do not assert a latency contract.
        if started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("native failure fixture hung after {:?}", started.elapsed());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let frames: Vec<serde_json::Value> = fs::read_to_string(stdout_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let result = frames.last().unwrap().clone();
    let conn = rusqlite::Connection::open(home.join("coven.sqlite3")).unwrap();
    let mut query = conn
        .prepare("SELECT payload_json FROM events WHERE kind = 'exit'")
        .unwrap();
    let events = query
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    (result, events)
}

#[cfg(unix)]
#[test]
fn native_failure_regression_malformed_stream_persists_terminal_event() {
    let (result, events) = native_failure_fixture("printf '%s\\n' 'not-json'\nexit 1", None);
    assert_eq!(result["is_error"], true);
    assert_eq!(
        events.len(),
        1,
        "protocol failure must leave terminal evidence"
    );
    assert_eq!(events[0]["status"], "failed");
    assert_eq!(events[0]["error"], result["error"]);
}

#[cfg(unix)]
#[test]
fn native_failure_regression_custom_privacy_redacts_synthesized_error() {
    let (result, events) = native_failure_fixture(
        "printf '%s\\n' 'provider rejected fixture-private-value' >&2\nexit 1",
        Some("extra_patterns = ['fixture-private-value']\n"),
    );
    let error = result["error"].as_str().unwrap();
    assert!(
        !error.contains("fixture-private-value"),
        "new error frame leaked configured private text"
    );
    assert!(error.contains("[REDACTED]"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["error"], result["error"]);
}

#[cfg(unix)]
#[test]
fn native_failure_regression_harness_error_is_bounded_utf8() {
    let error = "é".repeat(5000);
    let frame = serde_json::json!({"type":"result", "is_error":true, "error":error});
    let (result, events) =
        native_failure_fixture(&format!("printf '%s\\n' '{frame}'\nexit 1"), None);
    assert!(
        result["error"].as_str().unwrap().len() <= 4096,
        "terminal diagnostic exceeds byte budget"
    );
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["error"], result["error"]);
}

#[cfg(unix)]
#[test]
fn native_failure_regression_undrained_stderr_does_not_wedge_supervisor() {
    let (result, events) = native_failure_fixture_with_stderr(
        "dd if=/dev/zero bs=1024 count=2048 >&2 2>/dev/null\nexit 1",
        None,
        true,
        false,
    );
    assert_eq!(result["is_error"], true);
    assert_eq!(events.len(), 1);
}

#[cfg(unix)]
#[test]
fn native_failure_regression_closed_stdout_keeps_exit_event() {
    let (_, events) = native_failure_fixture_with_stderr(
        "while [ ! -f release-harness ]; do sleep 0.01; done\nexit 1",
        None,
        false,
        true,
    );
    assert_eq!(
        events.len(),
        1,
        "a disconnected consumer must not suppress persistence"
    );
    assert_eq!(events[0]["status"], "failed");
    assert_eq!(events[0]["exitCode"], 1);
    assert!(events[0]["error"]
        .as_str()
        .unwrap()
        .contains("exited with code 1"));
}

#[cfg(unix)]
#[test]
fn native_failure_regression_oversized_stderr_does_not_expose_secret_suffix() {
    let private = format!("BEGIN{}PRIVATE_SUFFIX_END", "x".repeat(6000));
    let (result, events) = native_failure_fixture(
        &format!("printf '%s\\n' '{private}' >&2\nexit 1"),
        Some("extra_patterns = ['BEGIN[^\\n]+END']\n"),
    );
    assert!(
        !result["error"].as_str().unwrap().contains("PRIVATE_SUFFIX"),
        "truncation removed redaction context"
    );
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["error"], result["error"]);
}

#[cfg(unix)]
#[test]
fn native_failure_regression_multiline_private_material_is_redacted_before_tail_selection() {
    let diagnostic = format!(
        "-----{} PRIVATE KEY-----\n{}PRIVATE_BODY_MARKER\n-----{} PRIVATE KEY-----",
        "BEGIN",
        "fixture-body-line\n".repeat(400),
        "END",
    );
    let (result, events) =
        native_failure_fixture(&format!("printf '%s\\n' '{diagnostic}' >&2\nexit 1"), None);
    let error = result["error"].as_str().unwrap();
    assert!(
        !error.contains("PRIVATE_BODY_MARKER") && !error.contains("fixture-body-line"),
        "tail selection lost multiline redaction context"
    );
    assert!(error.contains("[REDACTED]"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["error"], result["error"]);
}

#[cfg(unix)]
#[test]
fn command_construction_failure_marks_created_row_failed() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).unwrap();
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).unwrap();
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_codex = fake_bin.join("codex");
    fs::write(&fake_codex, "#!/bin/sh\nexit 0\n").unwrap();
    let mut permissions = fs::metadata(&fake_codex).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).unwrap();
    let path = std::env::join_paths(
        std::iter::once(fake_bin).chain(
            std::env::var_os("PATH")
                .iter()
                .flat_map(std::env::split_paths),
        ),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--model",
            "openai/bad;model",
            "--",
            "prompt",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .output_serialized()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("model id is unsafe"));
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3")).unwrap();
    let status: String = conn
        .query_row("SELECT status FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(status, "failed");
}

/// Cancelling Coven itself must also reap the separate Unix Codex session
/// group, then emit the terminal result that lets a bridge mark the session
/// failed instead of leaving it `running` forever.
#[cfg(unix)]
#[test]
fn codex_json_sigterm_reaps_descendants_and_marks_ledger_failed() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    const STARTUP_BUDGET: Duration = Duration::from_secs(30);
    const CLEANUP_BUDGET: Duration = Duration::from_secs(2);

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    let fake_codex = fake_bin.join("codex");
    fs::write(
        &fake_codex,
        r#"#!/bin/sh
sleep 10 </dev/null >/dev/null 2>&1 &
echo $! > descendant.pid
while :; do sleep 1; done
"#,
    )
    .expect("failed to write fake codex");
    let mut permissions = fs::metadata(&fake_codex)
        .expect("failed to stat fake codex")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_codex, permissions).expect("failed to chmod fake codex");

    let mut paths = vec![fake_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");
    let mut coven = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--",
            "wait for cancellation",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .expect("failed to spawn coven binary");

    let descendant_path = project_root.join("descendant.pid");
    let deadline = Instant::now() + STARTUP_BUDGET;
    while !descendant_path.exists() && Instant::now() < deadline {
        if let Some(status) = coven.try_wait().expect("failed polling coven") {
            panic!("coven exited before Codex fixture was ready: {status}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        descendant_path.exists(),
        "Codex fixture did not start before cancellation"
    );
    let signal_result = unsafe { libc::kill(coven.id() as libc::pid_t, libc::SIGTERM) };
    assert_eq!(
        signal_result,
        0,
        "failed to signal the Coven process: {}",
        std::io::Error::last_os_error()
    );
    let out = coven
        .wait_with_output()
        .expect("failed waiting for cancelled coven");

    assert!(
        !out.status.success(),
        "cancellation must return non-zero: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let result = frames.last().expect("result frame should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["is_error"], true);
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("cancelled by SIGTERM")),
        "cancellation detail should reach the client protocol: {result}"
    );

    let session_id = frames[0]["session_id"]
        .as_str()
        .expect("system frame carries stable Coven id");
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    let (status, exit_code): (String, Option<i32>) = conn
        .query_row(
            "SELECT status, exit_code FROM sessions WHERE id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("cancelled session should remain in the ledger");
    assert_eq!(status, "failed");
    assert_eq!(exit_code, Some(1));

    let descendant_pid = fs::read_to_string(&descendant_path)
        .expect("failed to read descendant pid")
        .trim()
        .to_string();
    let mut alive = true;
    let cleanup_deadline = Instant::now() + CLEANUP_BUDGET;
    while Instant::now() < cleanup_deadline {
        alive = Command::new("kill")
            .args(["-0", &descendant_pid])
            .stderr(Stdio::null())
            .status_serialized()
            .map(|status| status.success())
            .unwrap_or(false);
        if !alive {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        !alive,
        "cancelled Codex descendant {descendant_pid} should be reaped"
    );
}

#[cfg(windows)]
fn install_official_windows_codex_fixture(root: &std::path::Path) -> std::path::PathBuf {
    use std::fs;

    let fake_bin = root.join("bin");
    let package_root = root.join("node_modules").join("@openai").join("codex");
    let entry = package_root.join("bin").join("codex.js");
    let native_root = root
        .join("node_modules")
        .join("@openai")
        .join("codex-win32-x64");
    let native = native_root
        .join("vendor")
        .join("x86_64-pc-windows-msvc")
        .join("bin")
        .join("codex.exe");
    fs::create_dir_all(&fake_bin).expect("failed to create fake bin dir");
    fs::create_dir_all(entry.parent().unwrap()).expect("failed to create Codex package bin");
    fs::create_dir_all(native.parent().unwrap()).expect("failed to create native package bin");
    fs::write(&entry, "// official Codex entry fixture\n")
        .expect("failed to write Codex entry fixture");
    fs::write(
        package_root.join("package.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "@openai/codex",
            "bin": { "codex": "bin/codex.js" },
            "optionalDependencies": {
                "@openai/codex-win32-x64": "npm:@openai/codex@0.0.0-win32-x64"
            }
        }))
        .unwrap(),
    )
    .expect("failed to write Codex package metadata");
    fs::write(
        native_root.join("package.json"),
        serde_json::to_vec(&serde_json::json!({
            "name": "@openai/codex",
            "os": ["win32"],
            "cpu": ["x64"]
        }))
        .unwrap(),
    )
    .expect("failed to write native package metadata");
    fs::write(
        fake_bin.join("codex.cmd"),
        concat!(
            "@echo off\r\n",
            "\"%~dp0\\..\\node_modules\\@openai\\codex\\bin\\codex.js\" %*\r\n"
        ),
    )
    .expect("failed to write official Codex shim fixture");

    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/windows_codex_json_probe.rs");
    let compile = Command::new("rustc.exe")
        .args(["--edition=2021", "-o"])
        .arg(&native)
        .arg(&fixture)
        .output_serialized()
        .expect("failed to compile native Codex JSON probe");
    assert!(
        compile.status.success(),
        "native Codex JSON probe failed to compile: {}",
        String::from_utf8_lossy(&compile.stderr)
    );
    fake_bin
}

/// End-to-end Windows regression: an official npm `codex.cmd` is validated
/// and resolved to its native executable before launch. The native executable
/// must receive a multiline prompt through stdin (not cmd argv), and Coven
/// must surface its JSON response as an `assistant` frame. The second run
/// proves Cave can keep using the stable Coven ledger id while Coven resumes
/// the native Codex thread internally.
#[cfg(windows)]
#[test]
fn windows_official_codex_stream_json_emits_assistant_and_resumes_native_thread() {
    use std::fs;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    fs::write(
        coven_home.join("familiars.toml"),
        r#"[[familiar]]
id = "briar"
display_name = "Briar"
role = "Code and diagnostics"
description = "Windows Codex regression fixture"
"#,
    )
    .expect("failed to write familiar fixture");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = install_official_windows_codex_fixture(temp_dir.path());

    let mut paths = vec![fake_bin.clone()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");
    let prompt = "first line\nsecond line";
    let first = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--familiar",
            "briar",
            "--",
            prompt,
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .env("PATHEXT", ".CMD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        first.status.success(),
        "first Coven run failed: status={:?} stdout={} stderr={}",
        first.status,
        String::from_utf8_lossy(&first.stdout),
        String::from_utf8_lossy(&first.stderr),
    );
    let first_stdout = String::from_utf8(first.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = first_stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    let ledger_id = frames[0]["session_id"]
        .as_str()
        .expect("system frame carries stable Coven id")
        .to_string();
    let assistant = frames
        .iter()
        .find(|frame| frame["type"] == "assistant")
        .expect("Codex message must reach Coven assistant protocol");
    assert_eq!(assistant["message"]["content"][0]["text"], "reply for Cave");
    let result = frames.last().expect("result frame should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["is_error"], false);
    assert_eq!(result["harness_session_id"], "thread-789");
    let first_args =
        fs::read_to_string(project_root.join("args.txt")).expect("fake cmd should record argv");
    assert!(
        first_args.contains("--json"),
        "expected Codex JSON flag: {first_args:?}"
    );
    assert!(
        !first_args.contains("first line") && !first_args.contains("second line"),
        "prompt must be kept out of cmd.exe argv: {first_args:?}"
    );
    let stdin = fs::read_to_string(project_root.join("stdin.txt"))
        .expect("fake cmd should record stdin prompt");
    assert!(
        stdin.contains("[Identity: You are Briar, a Code and diagnostics. Respond as Briar, not as the underlying tool.]"),
        "familiar preamble should reach Codex exactly once: stdin={stdin:?}, argv={first_args:?}, stream={first_stdout:?}"
    );
    assert_eq!(
        stdin.matches("[Identity: You are Briar").count(),
        1,
        "familiar preamble must not be duplicated: {stdin:?}"
    );
    assert!(
        stdin.contains("first line"),
        "first prompt line missing: {stdin:?}"
    );
    assert!(
        stdin.contains("second line"),
        "second prompt line missing: {stdin:?}"
    );

    let second = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--continue",
            &ledger_id,
            "--",
            "follow-up",
        ])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .env("PATHEXT", ".CMD")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn resumed coven binary");
    assert!(
        second.status.success(),
        "resumed Coven run failed: status={:?} stdout={} stderr={}",
        second.status,
        String::from_utf8_lossy(&second.stdout),
        String::from_utf8_lossy(&second.stderr),
    );
    let resumed_args = fs::read_to_string(project_root.join("args.txt"))
        .expect("fake cmd should record resumed argv");
    assert!(
        resumed_args.contains("resume thread-789"),
        "stable Coven id should resolve to the native Codex thread: {resumed_args:?}"
    );
}

/// The no-output failure is exercised through the actual CLI, not just the
/// runner, because CovenCave's observed failure mode was a session that stayed
/// `running` forever with no terminal stream frame. The debug-only timeout
/// override keeps this integration regression bounded.
#[cfg(windows)]
#[test]
fn windows_silent_official_codex_emits_terminal_error_and_marks_session_failed() {
    use std::fs;

    let temp_dir = tempfile::tempdir().expect("failed to create temp dir");
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home).expect("failed to create coven home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root).expect("failed to create project root");
    let fake_bin = install_official_windows_codex_fixture(temp_dir.path());

    let mut paths = vec![fake_bin];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let path = std::env::join_paths(paths).expect("test PATH should be joinable");
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--stream-json", "--", "wait forever"])
        .current_dir(&project_root)
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .env("PATHEXT", ".CMD")
        .env("COVEN_TEST_CODEX_PROBE_SILENT", "1")
        .env("COVEN_TEST_CODEX_JSON_IDLE_TIMEOUT_MS", "150")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        !out.status.success(),
        "timeout must return a non-zero CLI status: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let frames: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("Coven stdout must remain JSONL"))
        .collect();
    assert_eq!(frames[0]["type"], "system");
    assert_eq!(frames[1]["type"], "user");
    assert!(
        !frames.iter().any(|frame| frame["type"] == "assistant"),
        "a silent Codex turn must not invent an assistant reply: {frames:?}"
    );
    let result = frames.last().expect("result frame should be last");
    assert_eq!(result["type"], "result");
    assert_eq!(result["is_error"], true);
    assert!(
        result["error"]
            .as_str()
            .is_some_and(|error| error.contains("machine-readable activity")),
        "timeout detail should reach the client protocol: {result}"
    );

    let session_id = frames[0]["session_id"]
        .as_str()
        .expect("system frame carries stable Coven id");
    let conn = rusqlite::Connection::open(coven_home.join("coven.sqlite3"))
        .expect("failed to open Coven session ledger");
    let (status, exit_code): (String, Option<i32>) = conn
        .query_row(
            "SELECT status, exit_code FROM sessions WHERE id = ?1",
            [session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("timed-out session should remain in the ledger");
    assert_eq!(status, "failed", "silent session must not remain running");
    assert!(
        exit_code.is_some_and(|code| code != 0),
        "timed-out session must persist a non-zero exit code: {exit_code:?}"
    );
}

#[test]
#[ignore = "requires built coven binary; run with `cargo test -- --ignored`"]
fn stream_json_emits_init_and_result_for_codex_dry_run() {
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args(["run", "codex", "--stream-json", "--detach", "ping"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        out.status.success(),
        "coven run --detach --stream-json failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
    );

    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        lines.len() >= 3,
        "expected at least 3 JSONL frames (system, user, result); got {lines:?}",
    );

    let first: serde_json::Value =
        serde_json::from_str(lines[0]).expect("first line is not valid JSON");
    assert_eq!(first["type"], "system");
    assert_eq!(first["subtype"], "init");
    assert!(first["session_id"].is_string());
    assert!(first["cwd"].is_string());

    let second: serde_json::Value =
        serde_json::from_str(lines[1]).expect("second line is not valid JSON");
    assert_eq!(second["type"], "user");
    assert_eq!(second["message"]["role"], "user");
    assert_eq!(second["message"]["content"][0]["type"], "text");
    assert_eq!(second["message"]["content"][0]["text"], "ping");

    let last: serde_json::Value =
        serde_json::from_str(lines.last().unwrap()).expect("last line is not valid JSON");
    assert_eq!(last["type"], "result");
    assert_eq!(last["subtype"], "success");
    assert_eq!(last["is_error"], false);

    // No --model passed: system.init carries a null model field.
    assert!(first["model"].is_null(), "model defaults to null: {first}");
}

#[test]
#[ignore = "requires built coven binary; run with `cargo test -- --ignored`"]
fn stream_json_init_echoes_requested_model_verbatim() {
    let out = Command::new(env!("CARGO_BIN_EXE_coven"))
        .args([
            "run",
            "codex",
            "--stream-json",
            "--detach",
            "--model",
            "openai/gpt-5.5",
            "ping",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)
        .expect("failed to spawn coven binary");

    assert!(
        out.status.success(),
        "coven run --detach --stream-json --model failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
    );

    let stdout = String::from_utf8(out.stdout).expect("stdout not utf-8");
    let first_line = stdout
        .lines()
        .find(|l| !l.trim().is_empty())
        .expect("expected at least one frame");
    let first: serde_json::Value =
        serde_json::from_str(first_line).expect("first line is not valid JSON");
    assert_eq!(first["type"], "system");
    assert_eq!(first["subtype"], "init");
    // system.init echoes the requested id verbatim (provider-qualified form
    // preserved) so Cave can confirm acceptance with an exact match.
    assert_eq!(first["model"], "openai/gpt-5.5");
}
