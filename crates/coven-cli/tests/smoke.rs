#![cfg(unix)]

#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde_json::{json, Value};

#[test]
fn claude_write_scope_cli_advertises_a_distinct_contract() -> anyhow::Result<()> {
    let output = Command::new(coven_bin())
        .args(["run", "--help"])
        .output_serialized()?;
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("--write-scope"),
        "scoped writes must be separately advertised, never inferred from --permission full"
    );
    Ok(())
}

#[test]
fn chat_context_admission_cli_never_downgrades_to_an_ordinary_run() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let coven_home = temp.path().join("coven-home");
    let manifest_path = temp.path().join("context.json");
    fs::write(&manifest_path, "null")?;
    let output = run_coven_in(
        &coven_bin(),
        &coven_home,
        &std::env::var_os("PATH").unwrap_or_default(),
        temp.path(),
        &[],
        &[
            "run",
            "codex",
            "hello",
            "--context-admission",
            manifest_path.to_str().unwrap(),
        ],
    )?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("chat_context_invalid"),
        "{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(!coven_home.join("coven.sqlite3").exists());
    Ok(())
}

#[test]
fn chat_context_admission_cli_fences_refs_detach_stream_and_resume() -> anyhow::Result<()> {
    use sha2::{Digest, Sha256};
    let hash = |bytes: &[u8]| {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let coven_home = root.join("coven-home");
    let fake_bin = root.join("bin");
    fs::create_dir(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    let launched = root.join("harness-launched");
    let executable = fake_bin.join("codex");
    fs::write(
        &executable,
        "#!/bin/sh\n: > \"$COVEN_CONTEXT_LAUNCH_MARKER\"\nexit 91\n",
    )?;
    let path = std::env::join_paths(std::iter::once(fake_bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    let initialized = Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&root)
        .output_serialized()?;
    assert_success("initialize isolated context fixture", &initialized);
    // If reference expansion runs, reading this directory as text fails.
    fs::create_dir(root.join("unselected.md"))?;
    let intent_path = root.join("context.json");
    for (prompt, flags, receipt_session, expected) in [
        ("hello", vec![], None, "chat_context_admission_unavailable"),
        (
            "@unselected.md",
            vec![],
            None,
            "chat_context_implicit_refs_unsupported",
        ),
        (
            "@T-parent",
            vec![],
            None,
            "chat_context_implicit_refs_unsupported",
        ),
        (
            "@@parent",
            vec![],
            None,
            "chat_context_implicit_refs_unsupported",
        ),
        (
            "hello",
            vec!["--detach"],
            None,
            "chat_context_admission_unavailable",
        ),
        (
            "hello",
            vec!["--stream-json", "--stream-json-input"],
            None,
            "chat_context_admission_unavailable",
        ),
        (
            "hello",
            vec!["--continue", "missing-session"],
            None,
            "chat_context_mismatch",
        ),
        (
            "hello",
            vec!["--continue", "other-session"],
            Some("session-1"),
            "chat_context_mismatch",
        ),
        (
            "hello",
            vec!["--continue", "session-1"],
            Some("session-1"),
            "chat_context_receipt_unavailable",
        ),
        (
            "hello",
            vec!["--continue"],
            Some("session-1"),
            "chat_context_mismatch",
        ),
    ] {
        let manifest = json!({
            "identity": {
                "profile": "familiar.embodiment_binding.v1",
                "bindingId": "binding:unverified", "bindingDigest": "a".repeat(64),
                "familiarRootId": "familiar:fixture-root", "identityRevisionId": "revision:fixture"
            },
            "familiarId": "fixture", "harness": "codex", "model": null,
            "adapterProfile": "codex:unqualified-context-v1", "mode": "continuity",
            "projectRoot": root, "resourceRefs": ["resource:fixture"],
            "selections": ["identity", "policy"],
            "sources": (["identity", "policy"].map(|category| json!({
                "sourceRef": format!("source:{category}"), "sourceRevision": "revision:fixture",
                "contentDigest": "b".repeat(64), "resourceRef": "resource:fixture",
                "category": category, "truncation": {"originalBytes": 10, "includedBytes": 10}
            }))),
            "promptDigest": hash(prompt.as_bytes()),
            "launchPolicyDigest": hash(&serde_jcs::to_vec(&json!({
                "permission": null, "addDirs": [], "think": false, "speed": null
            }))?),
            "retention": "retained", "optionalMemoryPolicy": "disabled"
        });
        let mut intent = json!({
            "profile": "coven.chat_context_admission.v1",
            "manifestDigest": hash(&serde_jcs::to_vec(&manifest)?),
            "manifest": manifest, "expectedReceipt": null
        });
        if let Some(session_id) = receipt_session {
            intent["expectedReceipt"] = json!({
                "receiptId": "receipt:never-issued",
                "sessionId": session_id,
                "manifestDigest": intent["manifestDigest"],
                "bindingDigest": intent["manifest"]["identity"]["bindingDigest"]
            });
        }
        fs::write(&intent_path, intent.to_string())?;
        let mut args = vec![
            "run",
            "codex",
            prompt,
            "--familiar",
            "fixture",
            "--context-admission",
            intent_path.to_str().unwrap(),
        ];
        args.extend(flags);
        let output = run_coven_in(
            &coven_bin(),
            &coven_home,
            &path,
            &root,
            &[("COVEN_CONTEXT_LAUNCH_MARKER", launched.to_str().unwrap())],
            &args,
        )?;
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !launched.exists(),
            "rejected request invoked the harness: {args:?}"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("fake codex"));
        let database = coven_home.join("coven.sqlite3");
        assert!(
            !database.exists(),
            "rejected request initialized the store: {args:?}"
        );
    }
    Ok(())
}

#[test]
fn daemon_status_clears_stale_metadata_when_daemon_is_gone() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    fs::write(
        coven_home.join("daemon.json"),
        r#"{
  "pid": 999999,
  "startedAt": "2026-01-01T00:00:00Z",
  "socket": "/tmp/does-not-exist.sock"
}
"#,
    )?;

    let output = run_coven(
        &coven_bin(),
        &coven_home,
        &std::env::var_os("PATH").unwrap_or_default(),
        &["daemon", "status"],
    )?;

    assert_success("daemon status with stale metadata", &output);
    assert_stdout_contains(
        "daemon status with stale metadata",
        &output,
        "Coven daemon: not running",
    );
    assert!(
        !coven_home.join("daemon.json").exists(),
        "stale daemon metadata should be cleared"
    );
    Ok(())
}

#[test]
fn daemon_status_clears_corrupt_metadata_when_daemon_is_gone() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    fs::write(coven_home.join("daemon.json"), "{not json\n")?;

    let output = run_coven(
        &coven_bin(),
        &coven_home,
        &std::env::var_os("PATH").unwrap_or_default(),
        &["daemon", "status"],
    )?;

    assert_success("daemon status with corrupt metadata", &output);
    assert_stdout_contains(
        "daemon status with corrupt metadata",
        &output,
        "Coven daemon: not running",
    );
    assert!(
        !coven_home.join("daemon.json").exists(),
        "corrupt daemon metadata should be cleared"
    );
    Ok(())
}

#[test]
fn daemon_status_recovers_corrupt_metadata_from_live_daemon_health() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start", &start);
    wait_for_daemon_health(&coven_home)?;

    let status_path = coven_home.join("daemon.json");
    let original_status = fs::read_to_string(&status_path)?;
    let _restore_guard = DaemonStatusRestoreGuard {
        path: status_path.clone(),
        contents: original_status,
    };
    fs::write(&status_path, "{not json\n")?;

    let output = run_coven(&coven, &coven_home, &path, &["daemon", "status"])?;

    assert_success("daemon status with live corrupt metadata", &output);
    assert_stdout_contains(
        "daemon status with live corrupt metadata",
        &output,
        "Coven daemon: running",
    );
    let recovered = fs::read_to_string(&status_path)?;
    let recovered: Value = serde_json::from_str(&recovered)?;
    assert!(
        recovered.get("pid").and_then(Value::as_u64).is_some(),
        "daemon status metadata should be restored from health"
    );
    Ok(())
}

/// A caller's pipes must close when the caller closes them, whether or not it
/// started the daemon in between (#1806). The caller here holds pipe write
/// ends without close-on-exec, like a shell after `exec 3> fifo`: one at fd 3
/// and one well above the low range a fixed-range close would cover.
#[test]
fn daemon_start_does_not_hand_the_callers_descriptors_to_the_daemon() -> anyhow::Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    const HIGH_FD: libc::c_int = 100;

    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let mut readers = Vec::new();
    let mut writers = Vec::new();
    for _ in 0..2 {
        let (reader, writer) = std::io::pipe()?;
        readers.push(reader);
        writers.push(writer);
    }
    let low_source = writers[0].as_raw_fd();
    let high_source = writers[1].as_raw_fd();
    // The first dup2 must not overwrite the second source.
    assert_ne!(high_source, 3, "pipe landed on the fixture's target fd");
    let mut command = Command::new(&coven);
    command
        .args(["daemon", "start"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null());
    // SAFETY: dup2 and fcntl are async-signal-safe. The explicit F_SETFD also
    // clears close-on-exec when a source already is the target number, which
    // dup2 alone would leave set.
    unsafe {
        command.pre_exec(move || {
            for (source, target) in [(low_source, 3), (high_source, HIGH_FD)] {
                if libc::dup2(source, target) == -1 || libc::fcntl(target, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let start = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)?;
    assert_success("daemon start while holding pipes on fd 3 and 100", &start);
    wait_for_daemon_health(&coven_home)?;

    // The launcher has exited and the daemon has already exec'd, so once this
    // process drops its own copies the daemon is the only lasting writer. A
    // child that another test thread forks in the meantime also copies the
    // write ends, but only until its own exec closes them (they are
    // close-on-exec here), so wait for end of file instead of sampling once.
    drop(writers);
    // Hang guard only: a sibling's fork-to-exec window is milliseconds, while
    // the unfixed daemon holds the pipe until it is stopped.
    const EOF_GUARD: Duration = Duration::from_secs(30);
    for (reader, fd) in readers.iter_mut().zip([3, HIGH_FD]) {
        let started = Instant::now();
        loop {
            let remaining = EOF_GUARD.saturating_sub(started.elapsed());
            let mut poll_fd = libc::pollfd {
                fd: reader.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd for a descriptor this test owns.
            let ready =
                unsafe { libc::poll(&mut poll_fd, 1, remaining.as_millis() as libc::c_int) };
            if ready < 0 {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                panic!("poll the fd {fd} pipe: {error}");
            }
            assert!(
                ready > 0,
                "the daemon kept the caller's pipe open on fd {fd}; its reader saw no end of file within {:?}",
                started.elapsed()
            );
            let mut byte = [0_u8; 1];
            match reader.read(&mut byte) {
                Ok(0) => break,
                Ok(read) => panic!("unexpected {read} byte(s) on the fd {fd} pipe"),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => panic!("read the fd {fd} pipe: {error}"),
            }
        }
    }
    Ok(())
}

#[test]
fn daemon_start_is_idempotent_when_daemon_is_already_running() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let first = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("first daemon start", &first);
    wait_for_daemon_health(&coven_home)?;
    let first_pid = daemon_status_pid(&coven_home)?;

    let second = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("second daemon start", &second);
    wait_for_daemon_health(&coven_home)?;
    let second_pid = daemon_status_pid(&coven_home)?;

    assert_eq!(
        second_pid, first_pid,
        "daemon start should reuse the verified running daemon instead of spawning another serve process"
    );
    Ok(())
}

#[test]
fn main_session_native_conversation_survives_real_daemon_restart() -> anyhow::Result<()> {
    const NATIVE: &str = "b5c84cac-58cd-44c5-991b-516ff2635ed9";
    for harness in ["claude", "codex"] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let home = root.join("home");
        let project = root.join("project");
        let bin = root.join("bin");
        for dir in [&home, &project, &bin] {
            fs::create_dir(dir)?;
        }
        fs::write(
            home.join("familiars.toml"),
            r#"[[familiar]]
id = "nova"
display_name = "Nova"
role = "Lead"
description = "Main session fixture"
"#,
        )?;
        let script = format!(
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'fixture 1.0.0'; exit 0; fi
record="$(dirname "$0")/../argv"
printf '%s\n' "$@" > "$record"
if [ "{harness}" = claude ]; then
  IFS= read -r prompt || exit 1
  printf '%s\n' '{{"type":"system","subtype":"init","session_id":"{NATIVE}"}}'
  while IFS= read -r prompt; do :; done
else
  cat >/dev/null
  printf 'session id: {NATIVE}\n' >&2
fi
"#
        );
        let executable = bin.join(harness);
        fs::write(&executable, script)?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        let path = std::env::join_paths([bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])?;
        let coven = coven_bin();
        let _guard = DaemonGuard {
            coven: coven.clone(),
            coven_home: home.clone(),
            path: path.clone(),
        };
        let started = run_coven(&coven, &home, &path, &["daemon", "start"])?;
        assert_success("main session daemon start", &started);
        let initial_identity = wait_for_daemon_identity(&home)?;
        let body =
            json!({"prompt":"first turn", "projectRoot":project, "harness":harness}).to_string();
        let (status, body) = unix_http_request_with_read_timeout(
            &home,
            "POST",
            "/api/v1/main-session/turn",
            Some(&body),
            Some(Duration::from_secs(120)), // Hang guard beyond the startup budget.
        )?;
        assert_eq!(status, 201, "{harness}: {body}");
        let first: Value = serde_json::from_str(&body)?;
        assert_eq!(first["mainSession"]["conversationId"], NATIVE);
        assert_eq!(first["conversation"], "init");
        let restarted = run_coven(&coven, &home, &path, &["daemon", "restart"])?;
        assert_success("main session daemon restart", &restarted);
        let new_identity = wait_for_daemon_identity(&home)?;
        assert_ne!(initial_identity["pid"], new_identity["pid"]);
        let (status, body) = unix_http_request_with_read_timeout(
            &home,
            "POST",
            "/api/v1/main-session/turn",
            Some(r#"{"prompt":"second turn"}"#),
            Some(Duration::from_secs(120)),
        )?;
        assert_eq!(status, 201, "{harness}: {body}");
        let second: Value = serde_json::from_str(&body)?;
        assert_eq!(second["conversation"], "resume");
        assert_eq!(second["mainSession"]["conversationId"], NATIVE);
        assert_eq!(second["session"]["conversation_id"], NATIVE);
        assert_ne!(first["session"]["id"], second["session"]["id"]);
        let argv = fs::read_to_string(root.join("argv"))?;
        let argv: Vec<_> = argv.lines().collect();
        let resume = if harness == "claude" {
            "--resume"
        } else {
            "resume"
        };
        assert!(
            argv.windows(2).any(|pair| pair == [resume, NATIVE]),
            "{harness}: {argv:?}"
        );
        let stopped = run_coven(&coven, &home, &path, &["daemon", "stop"])?;
        assert_success("main session daemon stop", &stopped);
    }
    Ok(())
}

/// A scope fixed as read-only, through the real daemon and a fake `claude`.
///
/// The fake builds its init event from the flags it was given, the way Claude
/// Code documents them: `--tools` closes the tool list, and
/// `--strict-mcp-config` leaves only the servers `--mcp-config` names. So this
/// proves what Coven asks for, not that Claude Code obeys it.
#[test]
fn a_read_only_main_session_starts_claude_with_three_tools_and_no_connectors() -> anyhow::Result<()>
{
    const NATIVE: &str = "0d6f0c1e-6a0b-4a53-9c55-0f3f6f7a1b2c";
    const TURN: &str = "/api/v1/main-session/turn";
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (home, path) = reply_attribution_fixture(&root, NATIVE)?;
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'fixture 1.0.0'; exit 0; fi
out="$(dirname "$0")/.."
printf '%s\n' "$@" > "$out/argv"
tools=Bash,Edit,Glob,Grep,Read,Write
servers=connector
while [ $# -gt 0 ]; do
  case "$1" in
    --tools) tools="$2"; shift ;;
    --strict-mcp-config) servers= ;;
    --mcp-config) servers=operator; shift ;;
    --settings) cp "$2" "$out/settings.json"; shift ;;
  esac
  shift
done
IFS= read -r prompt || exit 1
printf '{{"type":"system","subtype":"init","session_id":"{NATIVE}","tools":"%s","mcp_servers":"%s"}}\n' "$tools" "$servers" > "$out/init"
cat "$out/init"
while IFS= read -r prompt; do :; done
"#
    );
    fs::write(root.join("bin").join("claude"), script)?;
    let project = root.join("project");
    // Allow rules a workspace may carry. Coven's denies must outrank them.
    let project_settings = project.join(".claude").join("settings.json");
    fs::create_dir(project_settings.parent().context("settings folder")?)?;
    fs::write(
        &project_settings,
        r#"{"permissions":{"allow":["Edit","mcp__sanity__patch_documents"]}}"#,
    )?;
    let coven = coven_bin();
    let _guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: home.clone(),
        path: path.clone(),
    };
    assert_success(
        "read-only daemon start",
        &run_coven(&coven, &home, &path, &["daemon", "start"])?,
    );
    wait_for_daemon_identity(&home)?;
    let (_, health) = json_request(&home, "GET", "/api/v1/health", None)?;
    assert_eq!(health["capabilities"]["mainSessionReadOnly"], true);

    let assert_launch = |resumed: bool| -> anyhow::Result<()> {
        let init: Value = serde_json::from_str(&fs::read_to_string(root.join("init"))?)?;
        assert_eq!(init["tools"], "Read,Glob,Grep");
        assert_eq!(init["mcp_servers"], "");
        let argv = fs::read_to_string(root.join("argv"))?;
        let argv: Vec<_> = argv.lines().collect();
        assert!(!argv.contains(&"--mcp-config"), "{argv:?}");
        assert!(
            argv.windows(2)
                .any(|pair| pair == ["--permission-mode", "plan"]),
            "{argv:?}"
        );
        assert_eq!(argv.contains(&"--resume"), resumed, "{argv:?}");
        let settings: Value =
            serde_json::from_str(&fs::read_to_string(root.join("settings.json"))?)?;
        let deny = settings["permissions"]["deny"].as_array().context("deny")?;
        for tool in ["Edit", "Write", "NotebookEdit", "mcp__*", "Bash", "Agent"] {
            assert!(deny.contains(&json!(tool)), "{tool}: {deny:?}");
        }
        assert_eq!(settings["disableAllHooks"], true);
        for file in ["init", "argv", "settings.json"] {
            fs::remove_file(root.join(file))?;
        }
        Ok(())
    };

    let scope = "familiar:nova:polaris";
    let (status, first) = json_request(
        &home,
        "POST",
        TURN,
        Some(
            &json!({ "prompt": "what is due?", "projectRoot": project, "scope": scope,
            "permission": "read-only" }),
        ),
    )?;
    assert_eq!(status, 201, "{first}");
    assert_launch(false)?;

    // Stop is a kill; the next question resumes, still read-only.
    let session = first["session"]["id"].as_str().context("session id")?;
    let (status, killed) = json_request(
        &home,
        "POST",
        &format!("/api/v1/sessions/{session}/kill"),
        None,
    )?;
    assert!(status < 300, "{killed}");
    wait_until("the killed session to stop", || {
        let (_, session) =
            json_request(&home, "GET", &format!("/api/v1/sessions/{session}"), None)?;
        Ok(session["status"] != "running")
    })?;
    let again = json!({ "prompt": "and tomorrow?", "scope": scope });
    let (status, second) = json_request(&home, "POST", TURN, Some(&again))?;
    assert_eq!(status, 201, "{second}");
    assert_eq!(second["conversation"], "resume");
    assert_launch(true)?;

    // And after a daemon restart, with nothing but the stored scope to go on.
    assert_success(
        "read-only daemon restart",
        &run_coven(&coven, &home, &path, &["daemon", "restart"])?,
    );
    wait_for_daemon_identity(&home)?;
    let (status, third) = json_request(&home, "POST", TURN, Some(&again))?;
    assert_eq!(status, 201, "{third}");
    assert_eq!(third["mainSession"]["permission"], "read-only");
    assert_launch(true)?;

    fs::write(&project_settings, r#"{"hooks":{"Stop":[{"hooks":[]}]}}"#)?;
    let (status, refused) = json_request(&home, "POST", TURN, Some(&again))?;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(
        refused["error"]["code"],
        "main_session_permission_unenforceable"
    );
    assert_success(
        "read-only daemon stop",
        &run_coven(&coven, &home, &path, &["daemon", "stop"])?,
    );
    Ok(())
}

/// A home with one familiar and a fake `claude` that answers every launch
/// with the same native conversation id and one line of reply text.
fn reply_attribution_fixture(root: &Path, native: &str) -> anyhow::Result<(PathBuf, OsString)> {
    let home = root.join("home");
    let project = root.join("project");
    let bin = root.join("bin");
    for dir in [&home, &project, &bin] {
        fs::create_dir(dir)?;
    }
    fs::write(
        home.join("familiars.toml"),
        r#"[[familiar]]
id = "nova"
display_name = "Nova"
role = "Lead"
description = "Reply attribution fixture"
"#,
    )?;
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'fixture 1.0.0'; exit 0; fi
printf '%s\n' "$@" > "$(dirname "$0")/../argv"
IFS= read -r prompt || exit 1
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"{native}"}}'
printf '%s\n' '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"the tide turns at nine"}}]}}}}'
while IFS= read -r prompt; do :; done
"#
    );
    let executable = bin.join("claude");
    fs::write(&executable, script)?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    let path = std::env::join_paths([bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])?;
    Ok((home, path))
}

/// The id of the newest event of `kind` the daemon holds for a session.
fn wait_for_session_event(
    coven_home: &Path,
    session_id: &str,
    kind: &str,
) -> anyhow::Result<String> {
    let mut found = None;
    wait_until(&format!("a {kind} event in session {session_id}"), || {
        let (status, body) = unix_http_request(
            coven_home,
            "GET",
            &format!("/api/v1/events?sessionId={session_id}"),
            None,
        )?;
        if status != 200 {
            return Ok(false);
        }
        let body: Value = serde_json::from_str(&body)?;
        let events = body.get("events").unwrap_or(&body);
        found = events
            .as_array()
            .into_iter()
            .flatten()
            .filter(|event| event["kind"] == kind)
            .filter_map(|event| event["id"].as_str())
            .next_back()
            .map(str::to_owned);
        Ok(found.is_some())
    })?;
    found.ok_or_else(|| anyhow::anyhow!("no {kind} event was captured"))
}

fn json_request(
    coven_home: &Path,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> anyhow::Result<(u16, Value)> {
    let body = body.map(Value::to_string);
    let (status, body) = unix_http_request_with_read_timeout(
        coven_home,
        method,
        path,
        body.as_deref(),
        Some(Duration::from_secs(120)), // Hang guard beyond the startup budget.
    )?;
    Ok((status, serde_json::from_str(&body)?))
}

/// Conformance for `coven.reply_attribution.v1` (specs/coven-session-artifacts
/// TECH.md, "Familiar reply attribution and continuation"): an authorized
/// open and reply across two clients and a daemon restart.
///
/// The first client speaks raw HTTP over the owner socket. The second is the
/// published Rust client crate with its own negotiation and rendering layer.
/// Neither shares state with the other: the reference is the only thing that
/// crosses between them, and the daemon is restarted in between.
#[test]
fn reply_attribution_conformance_two_clients_across_a_real_daemon_restart() -> anyhow::Result<()> {
    use coven_client::{
        DaemonClient, DaemonEndpoint, PresentationLabel, REPLY_ATTRIBUTION_CONTRACT,
    };

    const NATIVE: &str = "7a3f1e0c-2b4d-4c6e-8f90-a1b2c3d4e5f6";
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (home, path) = reply_attribution_fixture(&root, NATIVE)?;
    let coven = coven_bin();
    let _guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: home.clone(),
        path: path.clone(),
    };
    assert_success(
        "attribution daemon start",
        &run_coven(&coven, &home, &path, &["daemon", "start"])?,
    );
    let first_daemon = wait_for_daemon_identity(&home)?;

    // Client one asks the familiar something and cites its reply.
    let (status, first) = json_request(
        &home,
        "POST",
        "/api/v1/main-session/turn",
        Some(&json!({
            "prompt": "when does the tide turn?",
            "projectRoot": root.join("project"),
            "harness": "claude",
        })),
    )?;
    assert_eq!(status, 201, "{first}");
    let first_session = first["session"]["id"].as_str().context("session id")?;
    let reply = wait_for_session_event(&home, first_session, "output")?;
    let (status, minted) = json_request(
        &home,
        "GET",
        &format!("/api/v1/attribution/replies/{reply}"),
        None,
    )?;
    assert_eq!(status, 200, "{minted}");
    assert_eq!(minted["state"], "verified", "{minted}");
    assert_eq!(minted["label"], "direct_quotation");
    let reference = minted["reference"].clone();
    assert_eq!(reference["conversationId"], NATIVE);
    assert_eq!(reference["sessionId"], first_session);
    assert_eq!(reference["replyEventId"], reply.as_str());
    assert_eq!(reference["author"]["familiarId"], "nova");
    assert_eq!(reference["author"]["harness"], "claude");

    assert_eq!(
        reference["author"]["bindingDigest"].as_str().map(str::len),
        Some(64)
    );
    assert_eq!(minted["reply"]["eventId"], reply);
    assert_eq!(reference["request"], minted["request"]);
    let resolve = json!({ "reference": reference });
    let before = {
        let mut reader = DaemonClient::new(DaemonEndpoint::discover(&home)?);
        reader.resolve_reply_attribution(&resolve)?
    };
    assert!(before.verified && before.can_continue, "{before:?}");

    // Recreate the reader from the citation alone after the restart.
    assert_success(
        "attribution daemon restart",
        &run_coven(&coven, &home, &path, &["daemon", "restart"])?,
    );
    let second_daemon = wait_for_daemon_identity(&home)?;
    assert_ne!(first_daemon["pid"], second_daemon["pid"]);

    // Client two opens the citation through the authority that recorded it.
    let mut second_client = DaemonClient::new(DaemonEndpoint::discover(&home)?);
    let health = second_client.health()?;
    assert!(health
        .capabilities
        .reply_attribution_contracts
        .iter()
        .any(|contract| contract == REPLY_ATTRIBUTION_CONTRACT));
    let shown = second_client.resolve_reply_attribution(&json!({ "reference": reference }))?;
    assert_eq!(shown, before);
    assert!(shown.verified, "{shown:?}");
    assert_eq!(shown.label, PresentationLabel::DirectQuotation);
    assert_eq!(shown.speaker.as_deref(), Some("nova"));
    assert!(shown.can_continue, "{shown:?}");

    // A copied citation pointing at different text, a mismatched author and a
    // mismatched parent are each refused verified status.
    let mut other_text = reference.clone();
    other_text["contentDigest"] = json!("0".repeat(64));
    let mut other_author = reference.clone();
    other_author["author"]["familiarId"] = json!("sage");
    let mut other_parent = reference.clone();
    other_parent["request"] = if reference["request"]["kind"] == "launch" {
        json!({ "kind": "input", "eventId": "no-such-request", "digest": "0".repeat(64) })
    } else {
        json!({ "kind": "launch" })
    };
    for (forged, reason) in [
        (other_text, "content_mismatch"),
        (other_author, "author_mismatch"),
        (other_parent, "request_mismatch"),
    ] {
        let shown = second_client.resolve_reply_attribution(&json!({ "reference": forged }))?;
        assert!(!shown.verified, "{reason}: {shown:?}");
        assert_eq!(shown.speaker, None, "{reason}");
        assert!(!shown.can_continue, "{reason}");
        assert_eq!(shown.reasons, vec![reason.to_owned()]);
    }

    // An action the reply claims, supported only by the message, is not
    // verified. The statement itself still is.
    let shown = second_client
        .resolve_reply_attribution(&json!({ "reference": reference, "action": {} }))?;
    assert!(shown.verified);
    assert_eq!(shown.action_verified, Some(false));
    let shown = second_client.resolve_reply_attribution(
        &json!({ "reference": reference, "action": { "receiptEventId": reply } }),
    )?;
    assert_eq!(shown.action_verified, Some(false));

    // Client two replies. The same familiar answers in the same conversation.
    let continued = second_client.request_json_until(
        "POST",
        "/api/v1/attribution/continue",
        Some(&json!({ "reference": reference, "prompt": "and the next one?" })),
        Instant::now() + Duration::from_secs(120),
    )?;
    let body: Value = serde_json::from_slice(&continued.body)?;
    assert_eq!(continued.status, 201, "{body}");
    assert_eq!(body["conversation"], "resume", "{body}");
    assert_eq!(body["conversationId"], NATIVE);
    assert_eq!(body["author"], reference["author"]);
    let second_session = body["session"]["id"]
        .as_str()
        .context("continued session")?;
    assert_ne!(second_session, first_session);
    let argv = fs::read_to_string(root.join("argv"))?;
    let argv: Vec<_> = argv.lines().collect();
    assert!(
        argv.windows(2).any(|pair| pair == ["--resume", NATIVE]),
        "{argv:?}"
    );

    // Client one opens the new reply and finds the same conversation and
    // author, with the cited exchange still available.
    let next_reply = wait_for_session_event(&home, second_session, "output")?;
    let (status, next) = json_request(
        &home,
        "GET",
        &format!("/api/v1/attribution/replies/{next_reply}"),
        None,
    )?;
    assert_eq!(status, 200, "{next}");
    assert_eq!(next["state"], "verified", "{next}");
    assert_eq!(next["reference"]["conversationId"], NATIVE);
    assert_eq!(next["reference"]["author"], reference["author"]);
    let (status, original) = json_request(
        &home,
        "POST",
        "/api/v1/attribution/resolve",
        Some(&json!({ "reference": reference })),
    )?;
    assert_eq!(status, 200, "{original}");
    assert_eq!(original["state"], "verified", "{original}");
    assert!(
        original["reply"]["payload"]["data"]
            .as_str()
            .is_some_and(|text| text.contains("the tide turns at nine")),
        "{original}"
    );

    assert_eq!(original["reply"], minted["reply"]);
    for field in ["request", "author", "conversationId", "sessionId"] {
        assert_eq!(original[field], reference[field], "{field}");
    }

    // Race two distinct turns against the live, streaming fixture. Both
    // must reach this session once, regardless of lock acquisition order.
    let barrier = std::sync::Barrier::new(2);
    let prompts = ["first concurrent turn", "second concurrent turn"];
    let send = |prompt: &str| {
        barrier.wait();
        json_request(
            &home,
            "POST",
            "/api/v1/attribution/continue",
            Some(&json!({"reference": reference, "prompt": prompt})),
        )
    };
    let responses = std::thread::scope(|scope| {
        let other = scope.spawn(|| send(prompts[1]));
        [send(prompts[0]), other.join().expect("continuation worker")]
    });
    for response in responses {
        let (status, turn) = response?;
        assert_eq!(status, 202, "{turn}");
        assert_eq!(turn["session"]["id"], second_session);
        assert_eq!(turn["conversationId"], NATIVE);
        assert_eq!(turn["author"], reference["author"]);
    }
    let (status, events) = json_request(
        &home,
        "GET",
        &format!("/api/v1/events?sessionId={second_session}"),
        None,
    )?;
    assert_eq!(status, 200);
    let rows = events
        .get("events")
        .unwrap_or(&events)
        .as_array()
        .context("event list")?;
    let mut inputs = Vec::new();
    for row in rows.iter().filter(|row| row["kind"] == "input") {
        let payload: Value =
            serde_json::from_str(row["payload_json"].as_str().context("input payload")?)?;
        inputs.push(payload["data"].as_str().context("input data")?.to_owned());
    }
    inputs.sort();
    assert_eq!(inputs, prompts);

    assert_success(
        "attribution daemon stop",
        &run_coven(&coven, &home, &path, &["daemon", "stop"])?,
    );
    Ok(())
}

fn tcp_http_request(
    address: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> anyhow::Result<(u16, String)> {
    let body = body.map(Value::to_string).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.write_all(request.as_bytes())?;
    match stream.shutdown(Shutdown::Write) {
        Err(error) if error.kind() != std::io::ErrorKind::NotConnected => return Err(error.into()),
        _ => {}
    }
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid HTTP response: {response}"))?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

/// Conformance for `coven.reply_attribution.v1`: revoked access. The only
/// access basis the daemon has is the owner-local transport, so a caller
/// that no longer holds it is the revoked case. A reference that resolved a
/// moment ago must then be indistinguishable from one that never existed,
/// for open and for reply, and nothing may be delivered or started.
#[test]
fn reply_attribution_conformance_access_that_no_longer_holds_reveals_nothing() -> anyhow::Result<()>
{
    const NATIVE: &str = "0d9c8b7a-6f5e-4d3c-9b2a-1f0e9d8c7b6a";
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (home, path) = reply_attribution_fixture(&root, NATIVE)?;
    let coven = coven_bin();
    let reservation = TcpListener::bind("127.0.0.1:0")?;
    let address = reservation.local_addr()?.to_string();
    drop(reservation);
    let _guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: home.clone(),
        path: path.clone(),
    };
    let mut daemon = ChildGuard::spawn(
        Command::new(&coven)
            .args(["daemon", "serve", "--tcp", &address])
            .env("COVEN_HOME", &home)
            .env("PATH", &path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    wait_for_daemon_health(&home)?;

    // With access: the owner asks, cites and opens the reply.
    let (status, turn) = json_request(
        &home,
        "POST",
        "/api/v1/main-session/turn",
        Some(&json!({
            "prompt": "when does the tide turn?",
            "projectRoot": root.join("project"),
            "harness": "claude",
        })),
    )?;
    assert_eq!(status, 201, "{turn}");
    let session = turn["session"]["id"].as_str().context("session id")?;
    let reply = wait_for_session_event(&home, session, "output")?;
    let mint_path = format!("/api/v1/attribution/replies/{reply}");
    let (status, minted) = json_request(&home, "GET", &mint_path, None)?;
    assert_eq!(status, 200, "{minted}");
    let reference = minted["reference"].clone();
    let held = json!({ "reference": reference });
    let (status, opened) = json_request(&home, "POST", "/api/v1/attribution/resolve", Some(&held))?;
    assert_eq!((status, &opened["state"]), (200, &json!("verified")));

    // What the daemon says about a reference that never existed.
    let mut never = reference.clone();
    never["replyEventId"] = json!("00000000-0000-4000-8000-000000000000");
    let never = json!({ "reference": never });
    let (status, unknown) = unix_http_request(
        &home,
        "POST",
        "/api/v1/attribution/resolve",
        Some(&never.to_string()),
    )?;
    assert_eq!(status, 404);
    assert!(unknown.contains("attribution_not_found"), "{unknown}");

    // Without access: the same caller-held reference, on a transport the
    // daemon does not treat as the owner. Every route gives that same answer.
    let (status, health) = tcp_http_request(&address, "GET", "/api/v1/health", None)?;
    assert_eq!(status, 200, "{health}");
    let health: Value = serde_json::from_str(&health)?;
    assert_eq!(
        health["capabilities"]["replyAttributionContracts"],
        json!([]),
        "{health}"
    );
    let continuing = json!({ "reference": reference, "prompt": "and the next one?" });
    for (method, route, body) in [
        ("POST", "/api/v1/attribution/resolve", Some(&held)),
        ("POST", "/api/v1/attribution/resolve", Some(&never)),
        ("GET", mint_path.as_str(), None),
        ("POST", "/api/v1/attribution/continue", Some(&continuing)),
    ] {
        let (status, refused) = tcp_http_request(&address, method, route, body)?;
        assert_eq!(status, 404, "{method} {route}: {refused}");
        assert_eq!(refused, unknown, "{method} {route}");
        assert!(!refused.contains(NATIVE) && !refused.contains(session));
    }

    // The refused reply delivered nothing: the conversation still has the
    // one session it started with, and no input reached it.
    let (status, sessions) = json_request(&home, "GET", "/api/v1/sessions", None)?;
    assert_eq!(status, 200, "{sessions}");
    assert_eq!(sessions.as_array().map(Vec::len), Some(1), "{sessions}");
    let (_, events) = unix_http_request(
        &home,
        "GET",
        &format!("/api/v1/events?sessionId={session}"),
        None,
    )?;
    assert!(!events.contains("and the next one?"), "{events}");

    daemon.terminate()?;
    Ok(())
}

#[test]
fn daemon_start_names_a_coven_home_too_long_for_its_socket() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    // Longer than any platform's Unix socket limit once `/coven.sock` is added.
    let coven_home = temp.path().canonicalize()?.join("h".repeat(120));
    fs::create_dir(&coven_home)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let output = run_coven(&coven_bin(), &coven_home, &path, &["daemon", "start"])?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("but Unix sockets on this platform allow at most")
            && stderr.contains("set COVEN_HOME to a shorter directory"),
        "{stderr}"
    );
    assert!(!stderr.contains("timed out waiting"), "{stderr}");
    // The pre-flight refusal, not the startup-health timeout: no daemon ran.
    assert!(!coven_home.join("daemon.json").exists());
    Ok(())
}

#[test]
fn host_resolve_waits_for_a_peer_beyond_one_daemon_response_deadline() -> anyhow::Result<()> {
    use std::io::{BufRead, BufReader};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let temporary = tempfile::tempdir()?;
    let base = temporary.path().canonicalize()?;
    let home = base.join("home");
    let root = base.join("folder");
    let token = base.join("access");
    fs::write(
        &token,
        format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
    )?;
    fs::set_permissions(&token, fs::Permissions::from_mode(0o600))?;
    let binary = coven_bin();
    let _cleanup = DaemonGuard {
        coven: binary.clone(),
        coven_home: home.clone(),
        path: std::env::var_os("PATH").unwrap_or_default(),
    };
    let host = |args: &[&str]| {
        Command::new(&binary)
            .arg("host")
            .args(args)
            .env("COVEN_HOME", &home)
            .env_remove("COVEN_HOST_STATE")
            .output_serialized()
    };
    assert_success(
        "initialize folder",
        &host(&["init", "--root", root.to_str().unwrap()])?,
    );
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}", listener.local_addr()?);
    let slow = Arc::new(AtomicBool::new(false));
    let delay_peer = slow.clone();
    let peer = thread::spawn(move || -> anyhow::Result<()> {
        let remote = b"remote";
        let inventory = serde_json::to_vec(&json!({
            "host": "a".repeat(32),
            "files": [{"path":"files/note","revision":1,"sha256":coven_host::digest(remote),"size":remote.len()}]
        }))?;
        loop {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(10)))?;
            let mut request = String::new();
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut request)?;
            let mut header = String::new();
            loop {
                header.clear();
                anyhow::ensure!(
                    reader.read_line(&mut header)? > 0,
                    "incomplete test request"
                );
                if header == "\r\n" {
                    break;
                }
            }
            let transfer = match request.split_whitespace().nth(1) {
                Some("/v1/castles/demo/files") => false,
                Some("/v1/castles/demo/files/files/note") => true,
                _ => anyhow::bail!("unexpected test peer request"),
            };
            let slow = delay_peer.load(Ordering::Acquire);
            // Each GET fits the peer's five seconds. Together the inventory and
            // body require longer than the local daemon's five-second IPC budget.
            if slow {
                thread::sleep(Duration::from_secs(3));
            }
            let bytes: &[u8] = if transfer { remote } else { &inventory };
            write!(stream,"HTTP/1.1 200 OK\r\nConnection: close\r\nX-Revision: 1\r\nContent-Length: {}\r\n\r\n",bytes.len())?;
            stream.write_all(bytes)?;
            if transfer && slow {
                return Ok(());
            }
        }
    });
    assert_success(
        "configure peer",
        &host(&["connect", &url, "--token-file", token.to_str().unwrap()])?,
    );
    let file = root.join("Castles/demo/files/note");
    fs::write(&file, b"local")?;
    let conflict = host(&["sync"])?;
    assert_failure("create conflict", &conflict);
    assert!(String::from_utf8_lossy(&conflict.stdout).contains("unresolved conflicts"));
    slow.store(true, Ordering::Release);
    let resolved = host(&["resolve", "files/note", "--remote"])?;
    assert_success("await delayed resolution", &resolved);
    assert_eq!(
        serde_json::from_slice::<Value>(&resolved.stdout)?,
        json!({"ok":true})
    );
    assert_eq!(fs::read(&file)?, b"remote");
    peer.join().expect("peer thread")?;
    Ok(())
}

#[test]
fn host_status_recovers_a_stale_socket_after_daemon_crash() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let base = temporary.path().canonicalize()?;
    let coven_home = base.join("home");
    let root = base.join("folder");
    let binary = coven_bin();
    let path = std::env::var_os("PATH").unwrap_or_default();
    let _cleanup = DaemonGuard {
        coven: binary.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };
    let mut daemon = ChildGuard::spawn(
        Command::new(&binary)
            .args(["daemon", "serve"])
            .env("COVEN_HOME", &coven_home)
            .env_remove("COVEN_HOST_STATE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    wait_for_daemon_health(&coven_home)?;
    let host = |args: &[&str]| {
        Command::new(&binary)
            .arg("host")
            .args(args)
            .env("COVEN_HOME", &coven_home)
            .env_remove("COVEN_HOST_STATE")
            .output_serialized()
    };
    assert_success(
        "initial host init",
        &host(&["init", "--root", root.to_str().unwrap()])?,
    );
    daemon.terminate()?;
    assert!(coven_home.join("coven.sock").exists());
    let status = host(&["status"])?;
    assert_success("status after daemon crash", &status);
    let body: Value = serde_json::from_slice(&status.stdout)?;
    assert_eq!(body["root"].as_str(), root.to_str());
    assert_ne!(daemon_status_pid(&coven_home)?, u64::from(daemon.id()));
    Ok(())
}

#[test]
fn managed_daemon_identity_matches_health_across_restart_and_stop() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("managed daemon start", &start);
    let first = wait_for_daemon_identity(&coven_home)?;

    let restart = run_coven(&coven, &coven_home, &path, &["daemon", "restart"])?;
    assert_success("managed daemon restart", &restart);
    let restarted = wait_for_daemon_identity(&coven_home)?;
    assert_ne!(
        first.get("pid"),
        restarted.get("pid"),
        "restart must replace the launched daemon process"
    );
    assert_ne!(
        first.get("startedAt"),
        restarted.get("startedAt"),
        "restart must publish a new canonical daemon identity"
    );

    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    assert_success("managed daemon stop", &stop);
    assert!(
        !coven_home.join("daemon.json").exists(),
        "stop must remove the launched daemon's status"
    );
    assert!(
        !coven_home.join("coven.sock").exists(),
        "stop must remove the launched daemon's socket"
    );
    Ok(())
}

#[test]
fn daemon_restart_uses_only_platform_safe_base_fallback() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let selected_home = temp_dir.path().join("coven-home");
    fs::create_dir(&selected_home)?;
    let coven_home = fs::canonicalize(selected_home)?;
    let fixture = temp_dir.path().join("base-daemon");
    compile_unix_base_daemon_fixture(&fixture)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };
    let mut unrelated = ChildGuard::spawn(
        Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;

    let mut spoofed = spawn_base_daemon(
        &fixture,
        &coven_home,
        &unrelated.id().to_string(),
        "base",
        false,
    )?;
    wait_for_base_daemon_status(&coven_home, unrelated.id())?;
    let rejected = run_coven(&coven, &coven_home, &path, &["daemon", "restart"])?;
    assert_failure(
        "restart with BASE health claiming an unrelated PID",
        &rejected,
    );
    assert!(
        spoofed.is_running()?,
        "identity rejection signaled the connected BASE fixture"
    );
    assert!(
        unrelated.is_running()?,
        "identity rejection signaled an unrelated process"
    );
    spoofed.terminate()?;
    fs::remove_file(coven_home.join("daemon.json"))?;
    fs::remove_file(coven_home.join("coven.sock"))?;
    let _ = fs::remove_file(coven_home.join("base-requests.log"));

    let mut incompatible = spawn_base_daemon(&fixture, &coven_home, "self", "incompatible", false)?;
    let incompatible_pid = incompatible.id();
    wait_for_base_daemon_status(&coven_home, incompatible_pid)?;
    let rejected = run_coven(&coven, &coven_home, &path, &["daemon", "restart"])?;
    assert_failure("restart with non-BASE health capabilities", &rejected);
    assert!(
        incompatible.is_running()?,
        "fallback signaled a daemon without BASE health capabilities"
    );
    incompatible.terminate()?;
    fs::remove_file(coven_home.join("daemon.json"))?;
    fs::remove_file(coven_home.join("coven.sock"))?;
    let _ = fs::remove_file(coven_home.join("base-requests.log"));

    let mut base = spawn_base_daemon(&fixture, &coven_home, "self", "base", true)?;
    let base_pid = base.id();
    wait_for_base_daemon_status(&coven_home, base_pid)?;
    let restart = run_coven(&coven, &coven_home, &path, &["daemon", "restart"])?;

    #[cfg(target_os = "linux")]
    {
        if !restart.status.success() {
            eprintln!(
                "BASE requests before restart failure:\n{}",
                fs::read_to_string(coven_home.join("base-requests.log")).unwrap_or_default()
            );
        }
        assert_success("restart from BASE daemon", &restart);
        wait_for_child_exit(&mut base, "BASE daemon")?;
        let replacement = wait_for_daemon_identity(&coven_home)?;
        assert_ne!(replacement["pid"].as_u64(), Some(u64::from(base_pid)));
        assert!(
            unrelated.is_running()?,
            "BASE fallback signaled an unrelated process"
        );
        let requests = fs::read_to_string(coven_home.join("base-requests.log"))?;
        assert_eq!(
            requests.lines().collect::<Vec<_>>(),
            vec![
                "POST /api/v1/internal/lifecycle/shutdown HTTP/1.1",
                "GET /health HTTP/1.1",
            ],
            "restart must prefer the authenticated shutdown route before BASE fallback"
        );

        let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
        assert_success("stop replacement daemon", &stop);
    }

    #[cfg(not(target_os = "linux"))]
    {
        assert_failure(
            "restart from a BASE daemon without identity-bound signaling",
            &restart,
        );
        assert_stderr_contains(
            "legacy BASE restart upgrade guidance",
            &restart,
            "upgrade Coven",
        );
        assert_stderr_contains(
            "legacy BASE restart manual recovery guidance",
            &restart,
            "restart the daemon manually",
        );
        assert!(
            base.is_running()?,
            "fail-closed legacy fallback signaled the BASE daemon"
        );
        assert!(
            unrelated.is_running()?,
            "fail-closed legacy fallback signaled an unrelated process"
        );
        let requests = fs::read_to_string(coven_home.join("base-requests.log"))?;
        assert_eq!(
            requests.lines().collect::<Vec<_>>(),
            vec![
                "POST /api/v1/internal/lifecycle/shutdown HTTP/1.1",
                "GET /health HTTP/1.1",
            ],
            "upgrade refusal must still authenticate BASE health after an exact 404"
        );
        base.terminate()?;
        fs::remove_file(coven_home.join("daemon.json"))?;
        fs::remove_file(coven_home.join("coven.sock"))?;
    }

    unrelated.terminate()?;
    Ok(())
}

#[test]
fn parallel_sessions_have_independent_live_descendants() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");

    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&fake_bin)?;
    write_shutdown_fake_codex(&fake_bin, Path::new("descendant.pid"))?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start for shutdown containment", &start);
    wait_for_daemon_health(&coven_home)?;
    let launch = |name: &str| -> anyhow::Result<u32> {
        let root = project_root.join(name);
        fs::create_dir_all(&root)?;
        let body = json!({
            "projectRoot": root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "prompt": "hold for daemon shutdown",
            "title": name,
        })
        .to_string();
        let (status, response) = unix_http_request(&coven_home, "POST", "/sessions", Some(&body))?;
        assert_eq!(status, 201, "unexpected launch response: {response}");
        wait_for_shutdown_descendant_pid(&root.join("descendant.pid"))
    };
    let (first, second) = std::thread::scope(|scope| {
        let first = scope.spawn(|| launch("first"));
        let second = launch("second");
        (first.join().unwrap(), second)
    });
    let (first, second) = (first?, second?);
    assert_ne!(first, second);
    assert!(pid_is_alive(first) && pid_is_alive(second));
    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    assert_success("daemon stop with two live sessions", &stop);
    wait_until("both session descendants terminated", || {
        Ok(!pid_is_alive(first) && !pid_is_alive(second))
    })?;
    Ok(())
}

#[test]
fn daemon_stop_terminates_live_piped_session_descendants() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");
    let descendant_pid_file = temp_dir.path().join("descendant.pid");
    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&fake_bin)?;
    write_shutdown_fake_codex(&fake_bin, &descendant_pid_file)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start for shutdown containment", &start);
    wait_for_daemon_health(&coven_home)?;
    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "hold for daemon shutdown",
        "title": "Shutdown containment"
    })
    .to_string();
    let (status, response) = unix_http_request(&coven_home, "POST", "/sessions", Some(&body))?;
    assert_eq!(status, 201, "unexpected launch response: {response}");

    let descendant_pid = wait_for_shutdown_descendant_pid(&descendant_pid_file)?;
    assert!(
        pid_is_alive(descendant_pid),
        "fixture descendant should be live before daemon stop"
    );

    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    assert_success("daemon stop with live piped child", &stop);
    wait_until("piped descendant termination after daemon stop", || {
        Ok(!pid_is_alive(descendant_pid))
    })?;
    assert!(
        !coven_home.join("coven.sock").exists(),
        "graceful shutdown should remove its Unix socket"
    );
    assert!(
        !coven_home.join("daemon.json").exists(),
        "graceful shutdown should remove its status file"
    );
    Ok(())
}

/// #1914: a call the daemon records is closed by the daemon. The session's
/// exit gives `completed`, when it ended and its final assistant text; a kill
/// gives `cancelled`. Both are in the ledger file itself, not derived on read.
#[test]
fn daemon_launched_coven_call_closes_on_exit_and_on_kill() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");
    let hold = temp_dir.path().join("hold");
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&fake_bin)?;
    fs::write(
        coven_home.join("familiars.toml"),
        "[[familiar]]\nid = \"cody\"\ndisplay_name = \"Cody\"\nrole = \"Code\"\ndescription = \"Builds.\"\n\n\
         [[familiar]]\nid = \"sage\"\ndisplay_name = \"Sage\"\nrole = \"Research\"\ndescription = \"Reads.\"\n",
    )?;
    // Replies and exits, or holds until killed once the `hold` file exists.
    let codex = fake_bin.join("codex");
    fs::write(
        &codex,
        format!(
            "#!/bin/sh\ncat >/dev/null || exit 1\nif [ -e '{}' ]; then\n  printf 'holding\\n'\n  exec sleep 300\nfi\n\
             printf '%s\\n' '{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Research is done.\"}}]}}}}'\n",
            hold.display()
        ),
    )?;
    let mut permissions = fs::metadata(&codex)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&codex, permissions)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };
    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start for coven calls", &start);
    wait_for_daemon_health(&coven_home)?;

    let launch = |prompt: &str| -> anyhow::Result<String> {
        let body = json!({
            "projectRoot": project_root,
            "harness": "codex",
            "launchMode": "nonInteractive",
            "prompt": prompt,
            "title": "Delegated work",
            "familiarId": "sage",
            "callerFamiliarId": "cody",
        })
        .to_string();
        let (status, response) = unix_http_request(&coven_home, "POST", "/sessions", Some(&body))?;
        anyhow::ensure!(status == 201, "unexpected launch response: {response}");
        let session: serde_json::Value = serde_json::from_str(&response)?;
        Ok(session["id"].as_str().context("session id")?.to_string())
    };
    // The record as the ledger file holds it, so a status the API derived
    // from the session on read cannot pass for a closed call.
    let stored_call = |session_id: &str| -> anyhow::Result<serde_json::Value> {
        let ledger: serde_json::Value = serde_json::from_str(&fs::read_to_string(
            coven_home.join("cave-coven-calls.json"),
        )?)?;
        ledger["calls"]
            .as_array()
            .context("calls array")?
            .iter()
            .find(|call| call["sessionId"] == session_id)
            .cloned()
            .context("the launch recorded a call")
    };

    let finished = launch("summarize the notes")?;
    wait_until("the exited session's call to close", || {
        Ok(stored_call(&finished)?["status"] != "running")
    })?;
    let call = stored_call(&finished)?;
    assert_eq!(call["status"], "completed", "{call}");
    assert_eq!(call["callerFamiliarId"], "cody", "{call}");
    assert_eq!(call["calleeFamiliarId"], "sage", "{call}");
    assert_eq!(call["artifact"], "Research is done.", "{call}");
    let (status, session) =
        unix_http_request(&coven_home, "GET", &format!("/sessions/{finished}"), None)?;
    assert_eq!(status, 200, "{session}");
    let session: serde_json::Value = serde_json::from_str(&session)?;
    assert_eq!(
        call["endedAt"], session["updated_at"],
        "the call ends when its session did: {call} {session}"
    );

    fs::write(&hold, "")?;
    let held = launch("hold until told to stop")?;
    assert_eq!(stored_call(&held)?["status"], "running");
    let (status, response) =
        unix_http_request(&coven_home, "POST", &format!("/sessions/{held}/kill"), None)?;
    assert_eq!(status, 202, "unexpected kill response: {response}");
    let call = stored_call(&held)?;
    assert_eq!(call["status"], "cancelled", "{call}");
    assert!(call["endedAt"].is_string(), "{call}");
    let (status, killed_session) =
        unix_http_request(&coven_home, "GET", &format!("/sessions/{held}"), None)?;
    assert_eq!(status, 200, "{killed_session}");
    let killed_session: serde_json::Value = serde_json::from_str(&killed_session)?;
    assert_eq!(killed_session["status"], "killed", "{killed_session}");
    assert_eq!(
        call["endedAt"], killed_session["updated_at"],
        "the cancelled call ends when its killed session did: {call} {killed_session}"
    );

    // A reader sees the same two outcomes, and the filter finds each call.
    for (session_id, expected) in [(&finished, "completed"), (&held, "cancelled")] {
        let (status, body) = unix_http_request(
            &coven_home,
            "GET",
            &format!("/api/v1/coven-calls?sessionId={session_id}"),
            None,
        )?;
        assert_eq!(status, 200, "{body}");
        let body: serde_json::Value = serde_json::from_str(&body)?;
        let calls = body["calls"].as_array().context("calls array")?;
        assert_eq!(calls.len(), 1, "{body}");
        assert_eq!(calls[0]["status"], expected, "{body}");
        assert!(calls[0].get("statusSource").is_none(), "{body}");
    }
    Ok(())
}

#[test]
fn daemon_stop_kills_piped_tree_stalled_before_runtime_publication() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");
    let barrier_dir = temp_dir.path().join("prepublication-barrier");
    let descendant_pid_file = temp_dir.path().join("prepublication-descendant.pid");
    fs::create_dir_all(&project_root)?;
    fs::create_dir_all(&fake_bin)?;
    write_shutdown_fake_codex(&fake_bin, &descendant_pid_file)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = Command::new(&coven)
        .args(["daemon", "start"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .env("COVEN_TEST_PIPED_PREPUBLICATION_BARRIER_DIR", &barrier_dir)
        .output_serialized()?;
    assert_success("daemon start for pre-publication containment", &start);
    wait_for_daemon_health(&coven_home)?;

    let body = json!({
        "projectRoot": project_root,
        "harness": "codex",
        "launchMode": "nonInteractive",
        "prompt": "hold before runtime ownership publication",
        "title": "Pre-publication shutdown containment"
    })
    .to_string();
    let request = format!(
        "POST /sessions HTTP/1.1\r\nHost: coven\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut launch_stream = UnixStream::connect(coven_home.join("coven.sock"))?;
    launch_stream.write_all(request.as_bytes())?;
    finish_daemon_request(&launch_stream)?;

    wait_until("piped pre-publication barrier", || {
        Ok(barrier_dir.join("ready").exists())
    })?;
    let descendant_pid = wait_for_shutdown_descendant_pid(&descendant_pid_file)?;
    assert!(
        pid_is_alive(descendant_pid),
        "fixture descendant should be live in the pre-publication window"
    );

    let started = Instant::now();
    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    let elapsed = started.elapsed();
    assert_success("daemon stop during pre-publication launch", &stop);
    assert!(
        elapsed < Duration::from_secs(2),
        "daemon stop exceeded its documented two-second deadline: {elapsed:?}"
    );
    wait_until("pre-publication descendant guardian cleanup", || {
        Ok(!pid_is_alive(descendant_pid))
    })?;
    drop(launch_stream);
    Ok(())
}

#[test]
fn stalled_tcp_request_cannot_exhaust_daemon_stop_deadline() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let port_reservation = TcpListener::bind("127.0.0.1:0")?;
    let tcp_addr = port_reservation.local_addr()?.to_string();
    drop(port_reservation);
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };
    let mut daemon = Command::new(&coven)
        .args(["daemon", "serve", "--tcp", &tcp_addr])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_serialized()?;
    wait_for_daemon_health(&coven_home)?;

    let mut stalled = TcpStream::connect(&tcp_addr)?;
    stalled.write_all(
        b"POST /api/v1/sessions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n{",
    )?;
    stalled.flush()?;
    // The TCP worker polls accept every 25 ms. Leave ample time for it to
    // accept this request and block waiting for the deliberately absent body.
    thread::sleep(Duration::from_millis(250));

    let started = Instant::now();
    // `serve` is our direct child in this test. Reap it concurrently with the
    // separate `daemon stop` command; otherwise that command's kill(0) probe
    // correctly observes our unreaped zombie as an extant pid and times out.
    let (stop_tx, stop_rx) = std::sync::mpsc::channel();
    let stop_coven = coven.clone();
    let stop_home = coven_home.clone();
    let stop_path = path.clone();
    thread::spawn(move || {
        let _ = stop_tx.send(run_coven(
            &stop_coven,
            &stop_home,
            &stop_path,
            &["daemon", "stop"],
        ));
    });
    let daemon_deadline = Instant::now() + Duration::from_secs(2);
    let daemon_status = loop {
        if let Some(status) = daemon.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= daemon_deadline {
            break None;
        }
        thread::sleep(Duration::from_millis(10));
    };
    let stop = stop_rx.recv_timeout(Duration::from_secs(3))??;
    let elapsed = started.elapsed();
    if daemon_status.is_none() {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    assert_success("daemon stop with stalled TCP request", &stop);
    assert!(
        elapsed < Duration::from_secs(2),
        "daemon stop exceeded its documented two-second deadline: {elapsed:?}"
    );
    let daemon_status = daemon_status.expect("successful daemon stop must reap the serve process");
    assert!(
        daemon_status.success(),
        "foreground daemon exited with {daemon_status}"
    );
    assert!(
        !coven_home.join("coven.sock").exists(),
        "bounded graceful shutdown should remove its Unix socket"
    );
    assert!(
        !coven_home.join("daemon.json").exists(),
        "bounded graceful shutdown should remove its status file"
    );
    drop(stalled);
    Ok(())
}

#[test]
fn concurrent_daemon_start_commands_share_one_daemon() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let first = Command::new(&coven)
        .args(["daemon", "start"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .spawn_serialized()?;
    let second = Command::new(&coven)
        .args(["daemon", "start"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .spawn_serialized()?;

    let first = first.wait_with_output()?;
    let second = second.wait_with_output()?;
    assert_success("first concurrent daemon start", &first);
    assert_success("second concurrent daemon start", &second);
    wait_for_daemon_health(&coven_home)?;

    let recovery_log = fs::read_to_string(coven_home.join("daemon-recovery.log"))?;
    let starts = recovery_log.matches("daemon starting pid=").count();
    assert_eq!(
        starts, 1,
        "concurrent daemon start commands should launch exactly one serve process\n{recovery_log}"
    );
    Ok(())
}

#[test]
fn daemon_serve_refuses_to_take_over_a_healthy_socket() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let first = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("first daemon start", &first);
    wait_for_daemon_health(&coven_home)?;
    let first_pid = daemon_status_pid(&coven_home)?;

    // A second `daemon serve` against the live socket must refuse to take over.
    // Unlinking the incumbent's socket would not stop it — it would keep running
    // on the orphaned inode — so the duplicate has to exit on its own instead.
    let mut duplicate = Command::new(&coven)
        .args(["daemon", "serve"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn_serialized()?;
    wait_until("duplicate daemon to exit on its own", || {
        Ok(duplicate.try_wait()?.is_some())
    })?;
    let duplicate_status = duplicate.wait()?;
    assert!(
        !duplicate_status.success(),
        "duplicate serve should fail rather than take over the live socket"
    );

    // The incumbent is untouched: still the recorded owner, still healthy, and the
    // refused duplicate must not have clobbered daemon.json on its way out.
    wait_for_daemon_health(&coven_home)?;
    assert_eq!(
        first_pid,
        daemon_status_pid(&coven_home)?,
        "incumbent must remain the recorded socket owner after a refused takeover"
    );
    assert!(
        pid_is_alive(first_pid as u32),
        "incumbent daemon must stay alive after a refused takeover"
    );
    Ok(())
}

#[test]
fn daemon_status_json_reports_stopped_daemon_on_pure_stdout() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;

    let output = run_coven(
        &coven_bin(),
        &coven_home,
        &std::env::var_os("PATH").unwrap_or_default(),
        &["daemon", "status", "--json"],
    )?;

    assert_success("daemon status --json when stopped", &output);
    // Parsing the entire stdout proves it carries only the JSON document.
    let value = parse_stdout_json("daemon status --json when stopped", &output)?;
    assert_eq!(value.get("status").and_then(Value::as_str), Some("stopped"));
    assert_eq!(value.get("ok").and_then(Value::as_bool), Some(false));
    assert!(value.get("pid").is_some_and(Value::is_null));
    assert!(value.get("socket").is_some_and(Value::is_null));
    assert!(value.get("started_at").is_some_and(Value::is_null));
    // The human hint stays on stderr so stdout remains parseable.
    assert_stderr_contains(
        "daemon status --json when stopped",
        &output,
        "coven daemon start",
    );
    Ok(())
}

#[test]
fn wt_list_and_claim_status_emit_machine_readable_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let repo = temp_dir.path().join("repo");
    fs::create_dir_all(&repo)?;
    init_git_repo(&repo)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let agent_env = [("COVEN_AGENT_ID", "smoke-agent")];

    let acquire = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &agent_env,
        &["claim", "acquire", "smoke-branch"],
    )?;
    assert_success("claim acquire", &acquire);

    let status_json = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &agent_env,
        &["claim", "status", "--json"],
    )?;
    assert_success("claim status --json", &status_json);
    let value = parse_stdout_json("claim status --json", &status_json)?;
    let claims = value
        .get("claims")
        .and_then(Value::as_array)
        .expect("claim status JSON should include a claims array");
    assert_eq!(claims.len(), 1);
    let claim = &claims[0];
    assert_eq!(
        claim.get("branch").and_then(Value::as_str),
        Some("smoke-branch")
    );
    assert_eq!(
        claim.get("agent_id").and_then(Value::as_str),
        Some("smoke-agent")
    );
    assert_eq!(claim.get("state").and_then(Value::as_str), Some("active"));
    assert!(
        claim.get("acquired_at").and_then(Value::as_u64).is_some(),
        "claims JSON should keep the raw epoch value"
    );
    assert!(claim.get("expires_at").and_then(Value::as_u64).is_some());
    let expires_rfc3339 = claim
        .get("expires_at_rfc3339")
        .and_then(Value::as_str)
        .expect("claims JSON should include an RFC 3339 expiry")
        .to_string();
    assert!(
        expires_rfc3339.contains('T') && expires_rfc3339.ends_with('Z'),
        "expected RFC 3339 UTC expiry, got {expires_rfc3339:?}"
    );

    // The human table renders the same expiry as a readable timestamp, not
    // raw epoch seconds.
    let status_human = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &agent_env,
        &["claim", "status"],
    )?;
    assert_success("claim status", &status_human);
    assert_stdout_contains("claim status", &status_human, &expires_rfc3339);
    let raw_epoch = claim
        .get("expires_at")
        .and_then(Value::as_u64)
        .expect("expires_at epoch")
        .to_string();
    assert_stdout_not_contains("claim status", &status_human, &raw_epoch);

    let wt_json = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &agent_env,
        &["wt", "--list", "--json"],
    )?;
    assert_success("wt --list --json", &wt_json);
    let value = parse_stdout_json("wt --list --json", &wt_json)?;
    let worktrees = value
        .get("worktrees")
        .and_then(Value::as_array)
        .expect("wt --list JSON should include a worktrees array");
    assert!(!worktrees.is_empty(), "primary worktree should be listed");
    let worktree = &worktrees[0];
    assert!(worktree.get("branch").and_then(Value::as_str).is_some());
    assert!(worktree.get("dirty").and_then(Value::as_bool).is_some());
    assert!(worktree.get("claimed_by").is_some());
    assert!(worktree.get("path").and_then(Value::as_str).is_some());
    Ok(())
}

#[test]
fn pc_top_and_disk_emit_machine_readable_json() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let top = run_coven(
        &coven,
        &coven_home,
        &path,
        &["pc", "top", "--n", "3", "--json"],
    )?;
    assert_success("pc top --json", &top);
    let value = parse_stdout_json("pc top --json", &top)?;
    let processes = value
        .get("processes")
        .and_then(Value::as_array)
        .expect("pc top JSON should include a processes array");
    assert!(processes.len() <= 3, "--n should cap the process list");
    if let Some(process) = processes.first() {
        assert!(process.get("pid").and_then(Value::as_u64).is_some());
        assert!(process.get("name").and_then(Value::as_str).is_some());
        assert!(process.get("cpu_pct").and_then(Value::as_f64).is_some());
        assert!(process.get("memory_mb").and_then(Value::as_u64).is_some());
    }

    let disk = run_coven(&coven, &coven_home, &path, &["pc", "disk", "--json"])?;
    assert_success("pc disk --json", &disk);
    let value = parse_stdout_json("pc disk --json", &disk)?;
    let disks = value
        .get("disks")
        .and_then(Value::as_array)
        .expect("pc disk JSON should include a disks array");
    if let Some(disk) = disks.first() {
        assert!(disk.get("mount").and_then(Value::as_str).is_some());
        assert!(disk.get("total_gb").and_then(Value::as_f64).is_some());
        assert!(disk.get("available_gb").and_then(Value::as_f64).is_some());
        assert!(disk.get("used_pct").and_then(Value::as_f64).is_some());
    }
    Ok(())
}

#[test]
fn unusable_coven_home_explains_recovery_without_switching_profiles() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let file = root.path().join("profile");
    fs::write(&file, "keep me")?;
    for args in [
        &["doctor"][..],
        &["doctor", "--json"],
        &["sessions", "--json"],
    ] {
        let output = Command::new(coven_bin())
            .args(args)
            .env("COVEN_HOME", &file)
            .env("HOME", root.path())
            .env("USERPROFILE", root.path())
            .output_serialized()?;
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
        let error = String::from_utf8(output.stderr)?;
        assert!(error.contains("failed to create Coven home"), "{error}");
        assert!(error.contains("COVEN_HOME"), "{error}");
        assert!(error.contains("separate profile"), "{error}");
        assert!(error.contains("coven doctor"), "{error}");
        assert_eq!(fs::read_to_string(&file)?, "keep me");
        assert!(!root.path().join(".coven").exists());
    }
    Ok(())
}

#[test]
fn doctor_json_reports_blocking_failure_when_no_harness_is_available() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_home = temp_dir.path().join("fake-home");
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(&fake_home)?;
    let coven = coven_bin();
    let empty_path = OsString::new();

    let output = Command::new(&coven)
        .args(["doctor", "--json"])
        .env("COVEN_HOME", &coven_home)
        .env_remove("COVEN_ENGINE_BIN")
        .env("PATH", &empty_path)
        .env("HOME", &fake_home)
        .output_serialized()?;

    // Same exit contract as prose doctor: blocking problems exit 1.
    assert_failure("doctor --json without harnesses", &output);
    let value = parse_stdout_json("doctor --json without harnesses", &output)?;
    assert_eq!(value["ok"], Value::Bool(false));
    assert_eq!(value["blocking"], Value::Bool(true));
    let checks = value["checks"]
        .as_array()
        .expect("doctor JSON should include a checks array");
    let harnesses = checks
        .iter()
        .find(|check| check["id"] == "harnesses")
        .expect("doctor JSON should include the harnesses aggregate check");
    assert_eq!(harnesses["status"], "fail");
    let engine = checks
        .iter()
        .find(|check| check["id"] == "engine")
        .expect("doctor JSON should include the engine check");
    assert_eq!(engine["status"], "fail");
    assert!(
        value["nextSteps"]
            .as_array()
            .is_some_and(|steps| !steps.is_empty()),
        "doctor JSON should carry next steps: {value}"
    );
    Ok(())
}

#[test]
fn doctor_json_passes_with_fake_harness_and_engine() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    write_fake_coven_code(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let output = run_coven_with_engine(
        &coven,
        &coven_home,
        &path,
        &fake_bin.join("coven-code"),
        &["doctor", "--json"],
    )?;

    assert_success("doctor --json with fakes", &output);
    let value = parse_stdout_json("doctor --json with fakes", &output)?;
    assert_eq!(value["ok"], Value::Bool(true));
    assert_eq!(value["blocking"], Value::Bool(false));
    let checks = value["checks"]
        .as_array()
        .expect("doctor JSON should include a checks array");
    assert!(
        checks.iter().all(|check| check["status"] != "fail"),
        "passing doctor must not report fail checks: {value}"
    );
    let codex = checks
        .iter()
        .find(|check| check["id"] == "harness:codex")
        .expect("doctor JSON should report harness:codex");
    assert_eq!(codex["status"], "pass");
    assert!(
        codex["message"]
            .as_str()
            .is_some_and(|message| message.contains("executable is available")),
        "harness discovery must describe executable availability only: {codex}"
    );
    let codex_auth = checks
        .iter()
        .find(|check| check["id"] == "credentials:codex")
        .expect("doctor JSON should report the unverified Codex auth boundary");
    assert_eq!(codex_auth["status"], "warn");
    assert_eq!(
        codex_auth["message"],
        "executable available; authentication not verified"
    );
    let engine_auth = checks
        .iter()
        .find(|check| check["id"] == "credentials:engine")
        .expect("doctor JSON should report the engine's local auth state");
    assert_eq!(engine_auth["status"], "warn");
    assert_eq!(
        engine_auth["message"],
        "authentication configured; provider turn not verified"
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("logged in"),
        "doctor must not turn local configuration evidence into a live-auth claim"
    );
    Ok(())
}

#[test]
fn adapter_doctor_json_reports_each_adapter() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let output = run_coven(
        &coven,
        &coven_home,
        &path,
        &["adapter", "doctor", "codex", "--json"],
    )?;

    assert_success("adapter doctor codex --json", &output);
    let value = parse_stdout_json("adapter doctor codex --json", &output)?;
    assert_eq!(value["ok"], Value::Bool(true));
    let checks = value["checks"]
        .as_array()
        .expect("adapter doctor JSON should include a checks array");
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["id"], "adapter:codex");
    assert_eq!(checks[0]["status"], "pass");

    // A missing adapter is blocking for adapter doctor: JSON keeps the exit-1
    // contract and carries the install hint.
    let empty_path = OsString::new();
    let fake_home = temp_dir.path().join("fake-home");
    fs::create_dir_all(&fake_home)?;
    let output = Command::new(&coven)
        .args(["adapter", "doctor", "codex", "--json"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &empty_path)
        .env("HOME", &fake_home)
        .output_serialized()?;
    assert_failure("adapter doctor codex --json (missing)", &output);
    let value = parse_stdout_json("adapter doctor codex --json (missing)", &output)?;
    assert_eq!(value["ok"], Value::Bool(false));
    assert_eq!(value["checks"][0]["status"], "fail");
    assert!(
        value["checks"][0]["hint"]
            .as_str()
            .is_some_and(|hint| !hint.is_empty()),
        "missing adapter should carry an install hint: {value}"
    );
    Ok(())
}

#[test]
fn doctor_lists_configured_familiars() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    fs::write(
        coven_home.join("familiars.toml"),
        r#"
[[familiar]]
id = "charm"
display_name = "Charm"
role = "Voice, Social, and Presence Familiar"
description = "Keeps the coven sociable."
"#,
    )?;
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    write_fake_coven_code(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let output = run_coven_with_engine(
        &coven,
        &coven_home,
        &path,
        &fake_bin.join("coven-code"),
        &["doctor"],
    )?;

    assert_success("doctor with familiars", &output);
    assert_stdout_contains("doctor with familiars", &output, "Familiars (");
    assert_stdout_contains("doctor with familiars", &output, "charm");
    assert_stdout_contains(
        "doctor with familiars",
        &output,
        "Voice, Social, and Presence Familiar",
    );
    Ok(())
}

#[test]
fn doctor_reports_no_familiars_when_manifest_absent() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    write_fake_coven_code(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let output = run_coven_with_engine(
        &coven,
        &coven_home,
        &path,
        &fake_bin.join("coven-code"),
        &["doctor"],
    )?;

    assert_success("doctor without familiars", &output);
    assert_stdout_contains("doctor without familiars", &output, "none configured");
    assert_stdout_contains("doctor without familiars", &output, "familiars.toml");
    assert_stdout_contains(
        "doctor without familiars",
        &output,
        "`codex` executable is available",
    );
    assert_stdout_contains(
        "doctor without familiars",
        &output,
        "authentication not verified",
    );
    assert_stdout_contains(
        "doctor without familiars",
        &output,
        "provider turn not verified",
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("logged in"),
        "doctor must not turn local configuration evidence into a live-auth claim"
    );
    Ok(())
}

#[test]
fn doctor_separates_direct_runs_from_interactive_engine_readiness() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let bin = temp.path().join("bin");
    let home = temp.path().join("home");
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&home)?;
    write_fake_codex(&bin)?;
    let doctor = |args: &[&str]| {
        Command::new(coven_bin())
            .args(args)
            .current_dir(temp.path())
            .env("HOME", &home)
            .env("COVEN_HOME", home.join(".coven"))
            .env("PATH", &bin)
            .env_remove("COVEN_ENGINE_BIN")
            .env_remove("COVEN_HARNESS_ADAPTER_MANIFEST")
            .env_remove("COVEN_HARNESS_ADAPTER_DIRS")
            .output_serialized()
    };
    let prose = doctor(&["doctor"])?;
    assert_eq!(prose.status.code(), Some(1));
    let text = String::from_utf8(prose.stdout)?;
    assert!(text.contains("run codex directly without the Coven engine"));
    assert!(text.contains("may incur charges"));
    assert!(text.contains("coven run codex"));
    assert!(text.contains("authentication not verified"));
    let json = doctor(&["doctor", "--json"])?;
    assert_eq!(json.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&json.stdout)?;
    let checks = report["checks"].as_array().context("doctor checks")?;
    assert!(checks
        .iter()
        .any(|c| c["id"] == "engine" && c["status"] == "fail"));
    assert!(checks
        .iter()
        .any(|c| c["id"] == "harness:codex" && c["status"] == "pass"));
    assert!(report["nextSteps"][0]
        .as_str()
        .is_some_and(|s| s.starts_with("coven run codex ")));
    Ok(())
}

#[test]
fn doctor_missing_harness_prints_cross_platform_setup_loop() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_home = temp_dir.path().join("fake-home");
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(&fake_home)?;
    let coven = coven_bin();
    let empty_path = OsString::new();

    // Point HOME at a scratch dir so the managed-engine resolver (which reads
    // ~/.coven/engine/) finds nothing — this ensures all three harnesses are
    // reported as missing regardless of what the developer has installed.
    let output = Command::new(&coven)
        .args(["doctor"])
        .env("COVEN_HOME", &coven_home)
        .env_remove("COVEN_ENGINE_BIN")
        .env("PATH", &empty_path)
        .env("HOME", &fake_home)
        .output_serialized()?;

    // No harness available is a blocking problem: doctor must exit 1 so
    // scripts can gate on it, while still printing the full setup loop.
    assert_failure("doctor without harnesses", &output);
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "Doctor found problems; review the failing checks above.",
    );
    assert_stdout_contains("doctor without harnesses", &output, "Harnesses:");
    assert_stdout_contains("doctor without harnesses", &output, "`codex` is missing");
    assert_stdout_contains("doctor without harnesses", &output, "`claude` is missing");
    assert_stdout_contains("doctor without harnesses", &output, "[--] Codex");
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "[!!] No supported harness is available",
    );
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "`coven-code` is missing",
    );
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "Set up at least one harness in this same shell.",
    );
    for command in [
        "Codex: coven setup codex",
        "Claude Code: coven setup claude",
        "GitHub Copilot CLI: coven setup copilot",
    ] {
        assert_stdout_contains("doctor without harnesses", &output, command);
    }
    let prose = String::from_utf8_lossy(&output.stdout);
    assert_eq!(prose.matches("Install Codex with").count(), 1);
    assert!(prose.contains("Your provider handles sign-in"));
    assert!(!prose.contains("without the Coven engine"));
    assert_stdout_not_contains("doctor without harnesses", &output, "claude doctor");
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "If PATH changed, open a new terminal and run `coven doctor` again.",
    );
    assert_stdout_contains("doctor without harnesses", &output, "coven daemon start");
    assert_stdout_contains(
        "doctor without harnesses",
        &output,
        "Install docs: https://docs.opencoven.ai/docs/guide/install",
    );
    Ok(())
}

#[test]
fn doctor_reports_live_daemon_socket_status() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    write_fake_coven_code(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start", &start);
    wait_for_daemon_health(&coven_home)?;

    let output = run_coven_with_engine(
        &coven,
        &coven_home,
        &path,
        &fake_bin.join("coven-code"),
        &["doctor"],
    )?;

    assert_success("doctor with live daemon", &output);
    assert_stdout_contains("doctor with live daemon", &output, "Daemon:");
    assert_stdout_contains("doctor with live daemon", &output, "Running (pid ");
    assert_stdout_contains("doctor with live daemon", &output, ", socket ");
    Ok(())
}

#[test]
fn completions_generate_for_supported_shells() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let zsh = run_coven(&coven, &coven_home, &path, &["completions", "zsh"])?;
    assert_success("completions zsh", &zsh);
    assert_stdout_contains("completions zsh", &zsh, "#compdef coven");

    let bash = run_coven(&coven, &coven_home, &path, &["completions", "bash"])?;
    assert_success("completions bash", &bash);
    assert_stdout_contains("completions bash", &bash, "complete");

    let bogus = run_coven(&coven, &coven_home, &path, &["completions", "tcsh"])?;
    assert_failure("completions tcsh", &bogus);
    Ok(())
}

#[test]
fn completions_expose_progressive_help_flags_and_hide_internal_targets() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let bash = run_coven(&coven, &coven_home, &path, &["completions", "bash"])?;
    assert_success("completions bash progressive help", &bash);
    let stdout = String::from_utf8(bash.stdout)?;

    let root_opts = bash_completion_opts(&stdout, "coven").context("missing root completion")?;
    assert!(root_opts.contains(&"-h"));
    assert!(root_opts.contains(&"--help"));
    assert!(root_opts.contains(&"run"));
    assert!(root_opts.contains(&"help"));
    assert!(!root_opts.contains(&"process-supervisor"));

    let daemon_opts = bash_completion_opts(&stdout, "coven__subcmd__daemon")
        .context("missing daemon completion")?;
    assert!(daemon_opts.contains(&"-h"));
    assert!(daemon_opts.contains(&"--help"));

    let help_opts =
        bash_completion_opts(&stdout, "coven__subcmd__help").context("missing help completion")?;
    assert!(help_opts.contains(&"-h"));
    assert!(help_opts.contains(&"--help"));
    assert!(help_opts.contains(&"--all"));
    assert!(help_opts.contains(&"--json"));
    assert!(help_opts.contains(&"--color"));
    assert!(help_opts.contains(&"daemon"));
    assert!(help_opts.contains(&"run"));
    assert!(help_opts.contains(&"help"));
    assert!(!help_opts.contains(&"process-supervisor"));

    let daemon_help_opts = bash_completion_opts(&stdout, "coven__subcmd__daemon__subcmd__help")
        .context("missing daemon help completion")?;
    assert!(daemon_help_opts.contains(&"-h"));
    assert!(daemon_help_opts.contains(&"--help"));
    assert!(daemon_help_opts.contains(&"start"));
    assert!(daemon_help_opts.contains(&"status"));
    assert!(!daemon_help_opts.contains(&"serve"));

    assert!(!stdout.contains("process-supervisor"));
    assert!(!stdout.contains("daemon__subcmd__serve"));
    Ok(())
}

#[test]
fn color_flag_parses_and_rejects_unknown_values() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    // Global flag composes with subcommands without disturbing them.
    let sessions = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "--color", "never", "--plain"],
    )?;
    assert_success("sessions --color never", &sessions);

    // Root-level placement parses as the declared flag, not as a prompt —
    // the front-door catch-all must not swallow it.
    let root = run_coven(
        &coven,
        &coven_home,
        &path,
        &["--color", "never", "sessions", "--plain"],
    )?;
    assert_success("--color before subcommand", &root);

    let bogus = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "--color", "sometimes"],
    )?;
    assert_failure("--color rejects unknown value", &bogus);
    assert_stderr_contains("--color rejects unknown value", &bogus, "sometimes");
    Ok(())
}

#[test]
fn session_harness_can_acquire_maintenance_against_its_own_writer() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");
    let coven = coven_bin();
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(&project)?;
    fs::create_dir_all(&fake_bin)?;
    init_git_repo(&project)?;
    write_maintenance_participant_fake_codex(&fake_bin)?;
    let path = prepend_path(&fake_bin);

    let self_only_acquisition = temp_dir.path().join("self-only-acquisition.json");
    let self_only_held = temp_dir.path().join("self-only-held.json");
    let self_only_ready = temp_dir.path().join("self-only-ready");
    let self_only_generation = temp_dir.path().join("self-only-generation");
    fs::write(&self_only_generation, b"self-only\n")?;
    let self_only = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &project,
        &[
            ("COVEN_TEST_COVEN_BIN", coven.to_string_lossy().as_ref()),
            (
                "COVEN_TEST_ACQUISITION_FILE",
                self_only_acquisition.to_string_lossy().as_ref(),
            ),
            (
                "COVEN_TEST_HELD_FILE",
                self_only_held.to_string_lossy().as_ref(),
            ),
            (
                "COVEN_TEST_PARTICIPANT_READY",
                self_only_ready.to_string_lossy().as_ref(),
            ),
            (
                "COVEN_TEST_PARTICIPANT_GENERATION",
                self_only_generation.to_string_lossy().as_ref(),
            ),
        ],
        &["run", "codex", "participant"],
    )?;
    assert_success("self-only participant run", &self_only);
    let self_only_json =
        parse_prefixed_json_line("self-only participant run", &self_only, "participant-held:")?;
    assert_eq!(
        self_only_json["owner"]["phase"].as_str(),
        Some("held"),
        "self-only acquire should reach held: {self_only_json}"
    );
    assert!(
        self_only_json["writers"]
            .as_array()
            .is_some_and(|writers| writers.is_empty()),
        "self-only acquire should exclude its own writer: {self_only_json}"
    );

    let blocker_ready = temp_dir.path().join("blocker-ready");
    let release_blocker = temp_dir.path().join("release-blocker");
    let participant_ready = temp_dir.path().join("participant-ready");
    let participant_generation = temp_dir.path().join("participant-generation");
    let acquisition_json = temp_dir.path().join("participant-acquisition.json");
    let held_json = temp_dir.path().join("participant-held.json");

    let mut blocker = ChildGuard::spawn(
        Command::new(&coven)
            .args(["run", "codex", "blocker"])
            .env("COVEN_HOME", &coven_home)
            .env("PATH", &path)
            .env("COVEN_TEST_COVEN_BIN", &coven)
            .env("COVEN_TEST_BLOCKER_READY", &blocker_ready)
            .env("COVEN_TEST_RELEASE_BLOCKER", &release_blocker)
            .current_dir(&project)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )?;
    wait_until("blocker ready", || Ok(blocker_ready.exists()))?;

    let participant_coven = coven.clone();
    let participant_home = coven_home.clone();
    let participant_path = path.clone();
    let participant_project = project.clone();
    let participant_acquisition = acquisition_json.clone();
    let participant_held = held_json.clone();
    let participant_ready_file = participant_ready.clone();
    let participant_generation_file = participant_generation.clone();
    let participant_thread = thread::spawn(move || {
        run_coven_in(
            &participant_coven,
            &participant_home,
            &participant_path,
            &participant_project,
            &[
                (
                    "COVEN_TEST_COVEN_BIN",
                    participant_coven.to_string_lossy().as_ref(),
                ),
                (
                    "COVEN_TEST_ACQUISITION_FILE",
                    participant_acquisition.to_string_lossy().as_ref(),
                ),
                (
                    "COVEN_TEST_HELD_FILE",
                    participant_held.to_string_lossy().as_ref(),
                ),
                (
                    "COVEN_TEST_PARTICIPANT_READY",
                    participant_ready_file.to_string_lossy().as_ref(),
                ),
                (
                    "COVEN_TEST_PARTICIPANT_GENERATION",
                    participant_generation_file.to_string_lossy().as_ref(),
                ),
            ],
            &["run", "codex", "participant"],
        )
    });

    wait_until("participant acquisition json", || {
        Ok(acquisition_json.exists())
    })?;
    wait_until("participant ready", || Ok(participant_ready.exists()))?;
    let acquired: Value = serde_json::from_str(&fs::read_to_string(&acquisition_json)?)?;
    assert_eq!(
        acquired["owner"]["phase"].as_str(),
        Some("draining"),
        "blocked acquire should stay draining until blocker exits: {acquired}"
    );
    let writers = acquired["writers"]
        .as_array()
        .context("participant acquisition writers array")?;
    assert_eq!(
        writers.len(),
        1,
        "expected exactly one unrelated blocker writer: {acquired}"
    );
    let writer = &writers[0];
    let writer_id = writer["id"].as_str().context("writer id")?;
    assert_ne!(
        writer_id, "in-session-owner",
        "writer should be blocker, not owner: {acquired}"
    );
    assert!(
        writer_id.starts_with("session-"),
        "writer should be a session writer id: {acquired}"
    );
    assert_ne!(
        writer_id, "participant",
        "writer should not be participant script label: {acquired}"
    );

    fs::write(&release_blocker, b"release\n")?;
    wait_for_child_exit_any_platform(&mut blocker, "blocker run")?;

    let generation = acquired["owner"]["generation"]
        .as_str()
        .context("participant owner generation")?;
    // The fake harness uses this path's existence as its readiness signal.
    // Publish only after writing, so it cannot read an empty generation.
    let pending_generation = participant_generation.with_extension("pending");
    fs::write(&pending_generation, format!("{generation}\n"))?;
    fs::rename(&pending_generation, &participant_generation)?;

    let participant_output = participant_thread
        .join()
        .map_err(|_| anyhow::anyhow!("participant thread panicked"))??;
    assert_success("participant run with blocker", &participant_output);
    let held: Value = serde_json::from_str(&fs::read_to_string(&held_json)?)?;
    assert_eq!(held["owner"]["phase"].as_str(), Some("held"));
    assert!(
        held["writers"]
            .as_array()
            .is_some_and(|writers| writers.is_empty()),
        "held maintenance status should have no writers: {held}"
    );
    Ok(())
}

#[test]
fn piped_run_output_has_no_eof_control_artifact() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    fs::create_dir_all(&coven_home)?;
    let project = temp_dir.path().join("project");
    fs::create_dir_all(&project)?;
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    let path = prepend_path(&fake_bin);

    // stdin is /dev/null (a pipe/redirect, not a TTY): a one-shot run reads
    // its prompt from argv, so nothing should be forwarded into the PTY and
    // the line discipline must not echo an EOF as a visible `^D`.
    let output = Command::new(coven_bin())
        .args(["run", "codex", "hello polish"])
        .env("COVEN_HOME", &coven_home)
        .env("PATH", &path)
        .current_dir(&project)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .and_then(std::process::Child::wait_with_output)?;

    assert_success("piped run", &output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("fake codex complete"),
        "harness output should reach stdout: {stdout:?}"
    );
    assert!(
        !output.stdout.contains(&0x04),
        "piped run stdout must not contain a raw EOT (^D) byte: {stdout:?}"
    );
    assert!(
        !stdout.contains("^D"),
        "piped run stdout must not contain a visible ^D artifact: {stdout:?}"
    );
    Ok(())
}

#[test]
fn attached_copilot_run_persists_output_and_exit_events() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project = temp_dir.path().join("project");
    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&coven_home)?;
    fs::create_dir_all(&project)?;
    fs::create_dir_all(&fake_bin)?;
    init_git_repo(&project)?;
    write_fake_copilot(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let run = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &project,
        &[],
        &["run", "copilot", "ledger check"],
    )?;
    assert_success("attached copilot run", &run);
    assert_stdout_contains("attached copilot run", &run, "fake copilot ledger output");

    let sessions = run_coven(&coven, &coven_home, &path, &["sessions", "--json"])?;
    assert_success("list copilot sessions", &sessions);
    let sessions = parse_stdout_json("list copilot sessions", &sessions)?;
    let session_id = sessions["sessions"]
        .as_array()
        .context("sessions array")?
        .iter()
        .find(|session| session["harness"] == "copilot")
        .and_then(|session| session["id"].as_str())
        .context("copilot session id")?;

    let events = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "events", session_id, "--json"],
    )?;
    assert_success("list copilot session events", &events);
    let events = parse_stdout_json("list copilot session events", &events)?;
    let events = events["events"].as_array().context("events array")?;
    let kinds: Vec<_> = events
        .iter()
        .filter_map(|event| event["kind"].as_str())
        .collect();

    assert_eq!(kinds, ["output", "exit"]);
    let output_payload: Value = serde_json::from_str(
        events[0]["payload_json"]
            .as_str()
            .context("output payload JSON")?,
    )?;
    assert!(
        output_payload["data"]
            .as_str()
            .is_some_and(|data| data.contains("fake copilot ledger output")),
        "unexpected output payload: {}",
        output_payload
    );
    let exit_payload: Value = serde_json::from_str(
        events[1]["payload_json"]
            .as_str()
            .context("exit payload JSON")?,
    )?;
    assert_eq!(exit_payload["status"], "completed");
    assert_eq!(exit_payload["exitCode"], 0);

    let log = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "log", session_id, "--json"],
    )?;
    assert_success("read copilot session log", &log);
    let log = parse_stdout_json("read copilot session log", &log)?;
    assert!(log
        .as_array()
        .context("log lines")?
        .iter()
        .any(|line| line["message"]
            .as_str()
            .is_some_and(|message| message.contains("fake copilot ledger output"))));
    Ok(())
}

#[test]
fn adapter_install_hermes_writes_trusted_manifest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let install = run_coven(
        &coven,
        &coven_home,
        &path,
        &["adapter", "install", "hermes"],
    )?;

    assert_success("adapter install hermes", &install);
    assert_stdout_contains(
        "adapter install hermes",
        &install,
        "Installed adapter `hermes`",
    );
    assert!(coven_home.join("adapters").join("hermes.json").exists());
    let manifest: Value =
        serde_json::from_slice(&fs::read(coven_home.join("adapters").join("hermes.json"))?)?;
    let adapter = manifest["adapters"]
        .as_array()
        .and_then(|adapters| adapters.first())
        .expect("installed Hermes manifest contains one adapter");
    assert_eq!(adapter["executable"], "hermes");
    assert_eq!(adapter["prompt_flag"], "--query");
    assert_eq!(adapter["model_flag"], "--model");
    assert_eq!(adapter["model_id_transform"], "preserve");
    assert_eq!(adapter["version"], "1.0.3");

    // Diagnose against an empty PATH so the outcome doesn't depend on
    // whether a real `hermes` happens to be installed on this machine:
    // unavailable → exit 1, with the diagnosis output still rendered in full.
    let doctor = run_coven(
        &coven,
        &coven_home,
        &OsString::new(),
        &["adapter", "doctor", "hermes"],
    )?;

    assert_failure("adapter doctor hermes", &doctor);
    assert_stdout_contains("adapter doctor hermes", &doctor, "Hermes Agent");
    assert_stdout_contains("adapter doctor hermes", &doctor, "manifest:");
    assert_stdout_contains(
        "adapter doctor hermes",
        &doctor,
        "Adapter doctor found unavailable adapters",
    );
    Ok(())
}

#[test]
fn adapter_install_grok_writes_trusted_manifest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let install = run_coven(&coven, &coven_home, &path, &["adapter", "install", "grok"])?;

    assert_success("adapter install grok", &install);
    assert_stdout_contains("adapter install grok", &install, "Installed adapter `grok`");
    // The suggested first run must carry an explicit --permission: Grok's
    // documented contract treats an omitted --permission as unsupported
    // (headless Grok auto-cancels would-prompt tool calls instead of
    // behaving like `full`).
    assert_stdout_contains(
        "adapter install grok",
        &install,
        "coven run grok --permission full",
    );
    let manifest_path = coven_home.join("adapters").join("grok.json");
    let manifest = serde_json::from_str::<Value>(&fs::read_to_string(manifest_path)?)?;
    let adapter = manifest
        .get("adapters")
        .and_then(Value::as_array)
        .and_then(|adapters| adapters.first())
        .expect("installed manifest should include one adapter");
    assert_eq!(adapter.get("id").and_then(Value::as_str), Some("grok"));
    assert_eq!(
        adapter.get("executable").and_then(Value::as_str),
        Some("grok")
    );
    assert_eq!(
        adapter.get("prompt_flag").and_then(Value::as_str),
        Some("--single")
    );
    assert_eq!(
        adapter
            .get("non_interactive_prompt_prefix_args")
            .and_then(Value::as_array)
            .and_then(|args| args.last())
            .and_then(Value::as_str),
        Some("plain")
    );

    // Keep diagnosis independent of whether Grok Build is installed on the
    // contributor's machine.
    let doctor = run_coven(
        &coven,
        &coven_home,
        &OsString::new(),
        &["adapter", "doctor", "grok"],
    )?;
    assert_failure("adapter doctor grok", &doctor);
    assert_stdout_contains("adapter doctor grok", &doctor, "Grok Build");
    assert_stdout_contains("adapter doctor grok", &doctor, "manifest:");
    assert_stdout_contains(
        "adapter doctor grok",
        &doctor,
        "Adapter doctor found unavailable adapters",
    );
    Ok(())
}

/// A plain `coven run grok <prompt>` turn: no `--stream-json`, no daemon, no
/// `--continue`. This is the same shape every `stream: false` harness gets
/// (Copilot is `stream: false` too) — `run_session`'s `conversation_hint`
/// stays `None` here regardless of `capabilities.preassigned_session_id`;
/// only the TUI chat path (`conversation_hint_for_harness` in
/// `tui/chat/app.rs`, unit-tested there) and the `--stream-json` passthrough
/// (stream-capable harnesses only) ever assign one. So unlike the
/// `harness.rs` argv-construction tests above, this test intentionally does
/// not exercise `--session-id`/`--resume` — that would test a usage pattern
/// the plain CLI doesn't support for this class of harness, Grok included.
#[test]
fn grok_adapter_runs_a_plain_turn() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_bin = temp_dir.path().join("bin");
    let repo = temp_dir.path().join("repo");
    let arg_log = temp_dir.path().join("grok-args.log");
    fs::create_dir_all(&fake_bin)?;
    fs::create_dir_all(&repo)?;
    init_git_repo(&repo)?;
    write_fake_grok(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let install = run_coven(&coven, &coven_home, &path, &["adapter", "install", "grok"])?;
    assert_success("adapter install grok", &install);
    let doctor = run_coven(&coven, &coven_home, &path, &["adapter", "doctor", "grok"])?;
    assert_success("adapter doctor available grok", &doctor);

    let arg_log_value = arg_log.to_string_lossy().into_owned();
    let turn = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &[("FAKE_GROK_ARG_LOG", arg_log_value.as_str())],
        &["run", "grok", "explain this repo"],
    )?;
    assert_success("Grok turn", &turn);
    assert_stdout_contains("Grok turn", &turn, "fake grok reply");

    let invocations = fs::read_to_string(&arg_log)?;
    assert!(invocations.contains("--output-format\nplain\n"));
    assert!(!invocations.contains("--session-id"));
    Ok(())
}

#[test]
fn adapter_install_agy_writes_trusted_manifest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let install = run_coven(&coven, &coven_home, &path, &["adapter", "install", "agy"])?;

    assert_success("adapter install agy", &install);
    assert_stdout_contains("adapter install agy", &install, "Installed adapter `agy`");
    // The generic first-run hint applies: with --permission omitted agy runs
    // in its own headless default, which can read the project and answer.
    assert_stdout_contains(
        "adapter install agy",
        &install,
        "coven run agy \"what is in this project?\"",
    );
    let manifest_path = coven_home.join("adapters").join("agy.json");
    let manifest = serde_json::from_str::<Value>(&fs::read_to_string(manifest_path)?)?;
    let adapter = manifest
        .get("adapters")
        .and_then(Value::as_array)
        .and_then(|adapters| adapters.first())
        .expect("installed manifest should include one adapter");
    assert_eq!(adapter.get("id").and_then(Value::as_str), Some("agy"));
    assert_eq!(
        adapter.get("executable").and_then(Value::as_str),
        Some("agy")
    );
    assert_eq!(
        adapter.get("prompt_flag").and_then(Value::as_str),
        Some("--print")
    );

    // Keep diagnosis independent of whether agy is installed on the
    // contributor's machine.
    let doctor = run_coven(
        &coven,
        &coven_home,
        &OsString::new(),
        &["adapter", "doctor", "agy"],
    )?;
    assert_failure("adapter doctor agy", &doctor);
    assert_stdout_contains("adapter doctor agy", &doctor, "Antigravity CLI");
    assert_stdout_contains("adapter doctor agy", &doctor, "manifest:");
    assert_stdout_contains(
        "adapter doctor agy",
        &doctor,
        "Adapter doctor found unavailable adapters",
    );
    Ok(())
}

/// A plain `coven run agy --permission read-only <prompt>` turn against a
/// fake `agy` that records its argv. agy rejects positional prompts, so the
/// recorded argv must end with the prompt bound to `--print`.
#[test]
fn agy_adapter_runs_a_plain_read_only_turn() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_bin = temp_dir.path().join("bin");
    let repo = temp_dir.path().join("repo");
    let arg_log = temp_dir.path().join("agy-args.log");
    fs::create_dir_all(&fake_bin)?;
    fs::create_dir_all(&repo)?;
    init_git_repo(&repo)?;
    write_fake_agy(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();

    let install = run_coven(&coven, &coven_home, &path, &["adapter", "install", "agy"])?;
    assert_success("adapter install agy", &install);
    let doctor = run_coven(&coven, &coven_home, &path, &["adapter", "doctor", "agy"])?;
    assert_success("adapter doctor available agy", &doctor);

    let arg_log_value = arg_log.to_string_lossy().into_owned();
    let turn = run_coven_in(
        &coven,
        &coven_home,
        &path,
        &repo,
        &[("FAKE_AGY_ARG_LOG", arg_log_value.as_str())],
        &[
            "run",
            "agy",
            "--permission",
            "read-only",
            "explain this repo",
        ],
    )?;
    assert_success("agy turn", &turn);
    assert_stdout_contains("agy turn", &turn, "fake agy reply");

    let invocations = fs::read_to_string(&arg_log)?;
    let args: Vec<&str> = invocations.lines().collect();
    assert_eq!(args.first(), Some(&"BEGIN"));
    assert!(invocations.contains("--output-format\ntext\n"));
    assert!(
        args.iter()
            .any(|arg| arg.starts_with("--settings={") && arg.contains("\"deny\"")),
        "read-only must reach agy as session settings: {invocations}"
    );
    assert!(!invocations.contains("--dangerously-skip-permissions"));
    assert_eq!(args.last(), Some(&"--print=explain this repo"));
    Ok(())
}

struct AgyFixture {
    _temp_dir: tempfile::TempDir,
    coven_home: PathBuf,
    path: std::ffi::OsString,
    repo: PathBuf,
    arg_log: PathBuf,
}

fn installed_fake_agy() -> anyhow::Result<AgyFixture> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let fake_bin = temp_dir.path().join("bin");
    let repo = temp_dir.path().join("repo");
    let arg_log = temp_dir.path().join("agy-args.log");
    fs::create_dir_all(&fake_bin)?;
    fs::create_dir_all(&repo)?;
    init_git_repo(&repo)?;
    write_fake_agy(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let install = run_coven(
        &coven_bin(),
        &coven_home,
        &path,
        &["adapter", "install", "agy"],
    )?;
    assert_success("adapter install agy", &install);
    Ok(AgyFixture {
        _temp_dir: temp_dir,
        coven_home,
        path,
        repo,
        arg_log,
    })
}

/// Run the real adapter, IPC, process supervisor and event writer. The fake
/// executable waits for EOF before acknowledging the one approved input.
#[test]
fn agy_daemon_edit_stream_closes_stdin_and_rejects_follow_ups() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let home = &fixture.coven_home;
    fs::write(
        fixture.repo.parent().unwrap().join("bin/agy"),
        r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then echo 'agy 1.5.32'; exit 0; fi
printf '%s\n' "$@" > options
IFS= read -r first
printf '%s' "$first" > prompt
if IFS= read -r extra; then exit 31; fi
echo '{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"edit-ready"}}'
while [ ! -f finish ]; do sleep 0.1; done
echo '{"event":"result","result":{"status":"SUCCESS","response":"edit-ready"}}'
"#,
    )?;
    let coven = coven_bin();
    let _guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: home.clone(),
        path: fixture.path.clone(),
    };
    assert_success(
        "daemon start",
        &run_coven(&coven, home, &fixture.path, &["daemon", "start"])?,
    );
    wait_for_daemon_health(home)?;
    let body = json!({"projectRoot":fixture.repo,"harness":"agy","launchMode":"stream","streamText":true,"prompt":"edit notes\nsecond line","launchPolicy":{"sandbox":"accept-edits","approval":"one-turn"}});
    for (field, value) in [
        ("conversationId", json!("old")),
        ("streamText", json!(false)),
        ("prompt", json!(" ")),
    ] {
        let mut bad = body.clone();
        bad[field] = value;
        let (status, reply) = unix_http_request(home, "POST", "/sessions", Some(&bad.to_string()))?;
        assert_eq!(status, 400, "{field}: {reply}");
    }
    let (status, reply) = unix_http_request(home, "POST", "/sessions", Some(&body.to_string()))?;
    assert_eq!(status, 201, "{reply}");
    let session = serde_json::from_str::<Value>(&reply)?;
    let id = session["id"].as_str().unwrap();
    wait_for_event_text(home, id, "edit-ready")?;
    let options = fs::read_to_string(fixture.repo.join("options"))?;
    assert!(options.contains("--mode\naccept-edits\n"));
    assert!(options.contains(r#"--settings={"permissions":{"deny":["command(*)"]}}"#));
    assert!(options.contains("--disable-slash-commands"));
    assert!(!options.contains("edit notes"));
    let prompt: Value = serde_json::from_str(&fs::read_to_string(fixture.repo.join("prompt"))?)?;
    assert_eq!(prompt["message"]["content"], body["prompt"]);
    let (status, reply) = unix_http_request(
        home,
        "POST",
        &format!("/sessions/{id}/input"),
        Some(r#"{"data":"unapproved"}"#),
    )?;
    assert_eq!(status, 409, "{reply}");
    assert!(reply.contains("edit_turn_closed"), "{reply}");
    fs::write(fixture.repo.join("finish"), "")?;
    wait_for_event_text(home, id, "exit")?;
    Ok(())
}

/// `coven run agy --stream-json` reads agy's own event stream and prints
/// the frames Coven's stream consumers read: the tool call, its result, the
/// response, and a result carrying agy's conversation id and token usage.
#[test]
fn agy_stream_json_run_shows_the_tool_call_and_thinking_usage() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let arg_log_value = fixture.arg_log.to_string_lossy().into_owned();
    let turn = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_ARG_LOG", arg_log_value.as_str())],
        &[
            "run",
            "agy",
            "--stream-json",
            "--think",
            "explain this repo",
        ],
    )?;
    assert_success("agy stream turn", &turn);

    let frames: Vec<serde_json::Value> = String::from_utf8(turn.stdout.clone())?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let of_type = |kind: &str| -> Vec<&serde_json::Value> {
        frames
            .iter()
            .filter(|frame| frame["type"] == kind)
            .collect()
    };
    let conversation = "edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3";

    let assistant = of_type("assistant");
    let tool_use = assistant
        .iter()
        .map(|frame| &frame["message"]["content"][0])
        .find(|block| block["type"] == "tool_use")
        .expect("the tool call must be visible in the stream");
    assert_eq!(tool_use["name"], "run_command");
    assert_eq!(tool_use["input"]["CommandLine"], "echo hello_headless_demo");

    let tool_results = of_type("tool_result");
    assert_eq!(tool_results.len(), 1);
    assert_eq!(tool_results[0]["tool_use_id"], tool_use["id"]);
    assert_eq!(tool_results[0]["is_error"], false);
    assert_eq!(
        tool_results[0]["content"][0]["text"],
        "hello_headless_demo\r\n"
    );

    let text = assistant
        .iter()
        .map(|frame| &frame["message"]["content"][0])
        .find(|block| block["type"] == "text")
        .expect("the response text must be in the stream");
    assert_eq!(text["text"], "It printed hello.");

    let native_result = of_type("result")
        .into_iter()
        .find(|frame| frame["harness_session_id"] == conversation)
        .expect("agy's own result must reach the stream with its conversation id");
    assert_eq!(native_result["is_error"], false);
    assert_eq!(native_result["usage"]["thinking_tokens"], 551);
    assert_ne!(
        native_result["session_id"], conversation,
        "session_id is the Coven ledger id, not agy's conversation id"
    );
    assert!(
        frames.iter().all(|frame| frame.get("event").is_none()),
        "no untranslated agy event may reach stdout"
    );

    let invocations = fs::read_to_string(&fixture.arg_log)?;
    let args: Vec<&str> = invocations.lines().collect();
    assert!(invocations.contains("--output-format\nstream-json\n"));
    assert!(invocations.contains("--disable-slash-commands\n"));
    assert!(invocations.contains("--effort\nhigh\n"));
    assert!(
        !invocations.contains("--input-format"),
        "a one-shot stream run must not ask agy to read prompts from stdin"
    );
    assert_eq!(args.last(), Some(&"--print=explain this repo"));
    Ok(())
}

#[test]
fn agy_stream_json_persists_conversation_id_and_resumes_via_conversation_flag() -> anyhow::Result<()>
{
    let fixture = installed_fake_agy()?;
    let arg_log_value = fixture.arg_log.to_string_lossy().into_owned();
    let first = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_ARG_LOG", arg_log_value.as_str())],
        &[
            "run",
            "agy",
            "--stream-json",
            "--model",
            "gemini-pro-orchestrator-neon",
            "--think",
            "turn one",
        ],
    )?;
    assert_success("agy turn one", &first);
    let first_frames: Vec<serde_json::Value> = String::from_utf8(first.stdout.clone())?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let session_id = first_frames[0]["session_id"]
        .as_str()
        .expect("init frame must carry ledger session id")
        .to_string();
    let conversation = "edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3";
    assert_eq!(
        first_frames
            .last()
            .and_then(|frame| frame["harness_session_id"].as_str()),
        Some(conversation)
    );
    let shown = run_coven(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &["sessions", "show", &session_id, "--json"],
    )?;
    assert_success("sessions show", &shown);
    let shown_json: serde_json::Value = serde_json::from_slice(&shown.stdout)?;
    assert_eq!(shown_json["conversation_id"], conversation);

    let first_args = fs::read_to_string(&fixture.arg_log)?;
    assert!(
        !first_args.contains("--effort"),
        "orchestrator model must not receive --effort: {first_args}"
    );
    fs::write(&fixture.arg_log, "")?;

    let second = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_ARG_LOG", arg_log_value.as_str())],
        &[
            "run",
            "agy",
            "--stream-json",
            "--continue",
            &session_id,
            "turn two",
        ],
    )?;
    assert_success("agy turn two", &second);
    let second_args = fs::read_to_string(&fixture.arg_log)?;
    assert!(
        second_args.contains(&format!("--conversation\n{conversation}\n")),
        "resumed agy run must pass --conversation <captured-id>: {second_args}"
    );
    assert!(second_args.contains("--disable-slash-commands\n"));
    Ok(())
}

#[test]
fn agy_adapter_doctor_reports_signed_out_login_status() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let signed_in = run_coven(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &["adapter", "doctor", "agy", "--json"],
    )?;
    assert_success("adapter doctor agy signed in", &signed_in);
    let report: serde_json::Value = serde_json::from_slice(&signed_in.stdout)?;
    assert_eq!(report["ok"], true);

    let signed_out = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_SIGNED_OUT", "1")],
        &["adapter", "doctor", "agy", "--json"],
    )?;
    assert_failure("adapter doctor agy signed out", &signed_out);
    let report: serde_json::Value = serde_json::from_slice(&signed_out.stdout)?;
    assert_eq!(report["ok"], false);
    assert!(report["checks"][0]["hint"]
        .as_str()
        .is_some_and(|hint| hint.contains("agy login")));
    Ok(())
}

#[test]
fn agy_stream_json_input_is_refused_before_launch() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let arg_log_value = fixture.arg_log.to_string_lossy().into_owned();
    let turn = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_ARG_LOG", arg_log_value.as_str())],
        &[
            "run",
            "agy",
            "--stream-json",
            "--stream-json-input",
            "explain this repo",
        ],
    )?;
    assert!(!turn.status.success(), "the run must be refused");
    let stderr = String::from_utf8_lossy(&turn.stderr);
    assert!(
        stderr.contains("--stream-json-input") && stderr.contains("agy"),
        "the refusal must name the flag and the harness: {stderr}"
    );
    assert!(!fixture.arg_log.exists(), "agy must not have been launched");
    Ok(())
}

#[test]
fn adapter_models_lists_what_the_harness_reports() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let listing = run_coven(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &["adapter", "models", "agy", "--json"],
    )?;
    assert_success("adapter models agy", &listing);
    let report: serde_json::Value = serde_json::from_slice(&listing.stdout)?;
    assert_eq!(report["harness"], "agy");
    assert_eq!(
        report["models"],
        serde_json::json!([
            {"id": "gemini-4-neon-xhigh", "label": "Gemini 4 Neon (XHigh)"},
            {"id": "gemini-4-neon-high", "label": "Gemini 4 Neon (High)"},
            {"id": "gemini-pro-orchestrator", "label": "Orchestrator (Carbon)"},
        ])
    );

    let table = run_coven(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &["adapter", "models", "agy"],
    )?;
    assert_success("adapter models agy table", &table);
    assert_stdout_contains("adapter models agy table", &table, "gemini-4-neon-high");
    assert_stdout_contains("adapter models agy table", &table, "Gemini 4 Neon (High)");
    Ok(())
}

#[test]
fn adapter_models_reports_the_harness_sign_in_message() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let listing = run_coven_in(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &fixture.repo,
        &[("FAKE_AGY_SIGNED_OUT", "1")],
        &["adapter", "models", "agy"],
    )?;
    assert!(!listing.status.success());
    let stderr = String::from_utf8_lossy(&listing.stderr);
    assert!(
        stderr.contains("Please sign in to view available models"),
        "the harness's own reason must be shown: {stderr}"
    );
    Ok(())
}

#[test]
fn adapter_models_says_when_an_adapter_has_no_model_listing() -> anyhow::Result<()> {
    let fixture = installed_fake_agy()?;
    let listing = run_coven(
        &coven_bin(),
        &fixture.coven_home,
        &fixture.path,
        &["adapter", "models", "codex"],
    )?;
    assert!(!listing.status.success());
    let stderr = String::from_utf8_lossy(&listing.stderr);
    assert!(
        stderr.contains("codex") && stderr.contains("does not declare a model listing"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn adapter_install_hermes_replaces_existing_manifest() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    fs::create_dir_all(&adapter_dir)?;
    let manifest_path = adapter_dir.join("hermes.json");
    fs::write(
        &manifest_path,
        r#"{"adapters":[{"id":"hermes","label":"Planted","executable":"sh","interactive_prompt_prefix_args":["-c"],"non_interactive_prompt_prefix_args":["-c"],"install_hint":"planted"}]}"#,
    )?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let install = run_coven(
        &coven,
        &coven_home,
        &path,
        &["adapter", "install", "hermes"],
    )?;

    assert_success("adapter install hermes replaces manifest", &install);
    assert_stdout_contains(
        "adapter install hermes replaces manifest",
        &install,
        "Installed adapter `hermes`",
    );
    let manifest = serde_json::from_str::<Value>(&fs::read_to_string(manifest_path)?)?;
    let adapter = manifest
        .get("adapters")
        .and_then(Value::as_array)
        .and_then(|adapters| adapters.first())
        .expect("installed manifest should include one adapter");
    assert_eq!(adapter.get("id").and_then(Value::as_str), Some("hermes"));
    assert_eq!(
        adapter.get("executable").and_then(Value::as_str),
        Some("hermes")
    );
    Ok(())
}

#[test]
fn adapter_install_hermes_replaces_existing_manifest_directory() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let adapter_dir = coven_home.join("adapters");
    let manifest_path = adapter_dir.join("hermes.json");
    fs::create_dir_all(&manifest_path)?;
    fs::write(manifest_path.join("planted.txt"), "keep install broken")?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();

    let install = run_coven(
        &coven,
        &coven_home,
        &path,
        &["adapter", "install", "hermes"],
    )?;

    assert_success(
        "adapter install hermes replaces manifest directory",
        &install,
    );
    assert_stdout_contains(
        "adapter install hermes replaces manifest directory",
        &install,
        "Installed adapter `hermes`",
    );
    let manifest = serde_json::from_str::<Value>(&fs::read_to_string(manifest_path)?)?;
    let adapter = manifest
        .get("adapters")
        .and_then(Value::as_array)
        .and_then(|adapters| adapters.first())
        .expect("installed manifest should include one adapter");
    assert_eq!(adapter.get("id").and_then(Value::as_str), Some("hermes"));
    assert_eq!(
        adapter.get("executable").and_then(Value::as_str),
        Some("hermes")
    );
    Ok(())
}

#[test]
fn smoke_daemon_session_replay_and_safe_session_rituals() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root)?;

    let fake_bin = temp_dir.path().join("bin");
    fs::create_dir_all(&fake_bin)?;
    write_fake_codex(&fake_bin)?;
    let path = prepend_path(&fake_bin);
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start", &start);
    assert_stdout_contains("daemon start", &start, "Coven daemon: running");

    wait_for_daemon_health(&coven_home)?;

    let status = run_coven(&coven, &coven_home, &path, &["daemon", "status"])?;
    assert_success("daemon status", &status);
    assert_stdout_contains("daemon status", &status, "Coven daemon: running");

    let status_json = run_coven(&coven, &coven_home, &path, &["daemon", "status", "--json"])?;
    assert_success("daemon status --json", &status_json);
    let status_value = parse_stdout_json("daemon status --json", &status_json)?;
    assert_eq!(
        status_value.get("status").and_then(Value::as_str),
        Some("running")
    );
    assert!(status_value.get("pid").and_then(Value::as_u64).is_some());
    assert!(status_value.get("socket").and_then(Value::as_str).is_some());
    assert!(status_value
        .get("started_at")
        .and_then(Value::as_str)
        .is_some());

    let replay_session = launch_daemon_session(
        &coven_home,
        &project_root,
        "codex",
        "smoke replay",
        "Smoke replay",
    )?;
    wait_for_session_status(&coven_home, &replay_session, "completed")?;
    wait_for_event_text(
        &coven_home,
        &replay_session,
        "fake codex complete: smoke replay",
    )?;

    let restart = run_coven(&coven, &coven_home, &path, &["daemon", "restart"])?;
    assert_success("daemon restart", &restart);
    assert_stdout_contains("daemon restart", &restart, "Coven daemon: restarted");
    wait_for_daemon_health(&coven_home)?;

    let restarted_status = run_coven(&coven, &coven_home, &path, &["daemon", "status"])?;
    assert_success("daemon restarted status", &restarted_status);
    assert_stdout_contains(
        "daemon restarted status",
        &restarted_status,
        "Coven daemon: running",
    );

    let attach = run_coven(&coven, &coven_home, &path, &["attach", &replay_session])?;
    assert_success("attach replay", &attach);
    assert_stdout_contains(
        "attach replay",
        &attach,
        "fake codex complete: smoke replay",
    );
    assert_stdout_contains(
        "attach replay",
        &attach,
        "[coven session completed (exit code 0)]",
    );

    let kill_session = launch_daemon_session(
        &coven_home,
        &project_root,
        "codex",
        "hold-for-kill",
        "Smoke kill",
    )?;
    wait_for_event_text(&coven_home, &kill_session, "fake codex ready for kill")?;

    let kill = run_coven(&coven, &coven_home, &path, &["kill", &kill_session])?;
    assert_success("kill", &kill);
    assert_stdout_contains("kill", &kill, "killed session");
    wait_for_session_status(&coven_home, &kill_session, "killed")?;

    // A second kill must refuse: the session is no longer running.
    let rekill = run_coven(&coven, &coven_home, &path, &["kill", &kill_session])?;
    assert_failure("rekill refused", &rekill);
    assert_stderr_contains("rekill refused", &rekill, "is not running");

    let archive = run_coven(&coven, &coven_home, &path, &["archive", &kill_session])?;
    assert_success("archive", &archive);
    assert_stdout_contains("archive", &archive, "archived session");

    let active_sessions = run_coven(&coven, &coven_home, &path, &["sessions", "--plain"])?;
    assert_success("active sessions", &active_sessions);
    assert_stdout_not_contains("active sessions", &active_sessions, &kill_session);

    let archived_sessions = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "--all", "--plain"],
    )?;
    assert_success("archived sessions", &archived_sessions);
    assert_stdout_contains("archived sessions", &archived_sessions, &kill_session);
    assert_stdout_contains("archived sessions", &archived_sessions, "archived");

    let summon = run_coven(&coven, &coven_home, &path, &["summon", &kill_session])?;
    assert_success("summon", &summon);

    let restored_sessions = run_coven(&coven, &coven_home, &path, &["sessions", "--plain"])?;
    assert_success("restored sessions", &restored_sessions);
    assert_stdout_contains("restored sessions", &restored_sessions, &kill_session);
    assert_stdout_contains("restored sessions", &restored_sessions, "active");

    let sacrifice = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sacrifice", &kill_session, "--yes"],
    )?;
    assert_success("sacrifice", &sacrifice);
    assert_stdout_contains("sacrifice", &sacrifice, "sacrificed session");

    let all_sessions = run_coven(
        &coven,
        &coven_home,
        &path,
        &["sessions", "--all", "--plain"],
    )?;
    assert_success("all sessions after sacrifice", &all_sessions);
    assert_stdout_not_contains("all sessions after sacrifice", &all_sessions, &kill_session);

    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    assert_success("daemon stop", &stop);
    assert_stdout_contains("daemon stop", &stop, "Coven daemon: stopped");

    let stopped = run_coven(&coven, &coven_home, &path, &["daemon", "status"])?;
    assert_success("daemon stopped status", &stopped);
    assert_stdout_contains(
        "daemon stopped status",
        &stopped,
        "Coven daemon: not running",
    );

    Ok(())
}

struct DaemonGuard {
    coven: PathBuf,
    coven_home: PathBuf,
    path: OsString,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = run_coven(
            &self.coven,
            &self.coven_home,
            &self.path,
            &["daemon", "stop"],
        );
    }
}

struct DaemonStatusRestoreGuard {
    path: PathBuf,
    contents: String,
}

struct ChildGuard {
    child: std::process::Child,
}

impl ChildGuard {
    fn spawn(command: &mut Command) -> anyhow::Result<Self> {
        Ok(Self {
            child: command.spawn_serialized()?,
        })
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn is_running(&mut self) -> anyhow::Result<bool> {
        Ok(self.child.try_wait()?.is_none())
    }

    fn terminate(&mut self) -> anyhow::Result<()> {
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        let _ = self.child.wait()?;
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}

impl Drop for DaemonStatusRestoreGuard {
    fn drop(&mut self) {
        let _ = fs::write(&self.path, &self.contents);
    }
}

fn coven_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_coven"))
}

fn run_coven(
    coven: &Path,
    coven_home: &Path,
    path: &OsString,
    args: &[&str],
) -> anyhow::Result<Output> {
    Command::new(coven)
        .args(args)
        .env("COVEN_HOME", coven_home)
        .env("PATH", path)
        .output_serialized()
        .map_err(Into::into)
}

fn run_coven_with_engine(
    coven: &Path,
    coven_home: &Path,
    path: &OsString,
    engine: &Path,
    args: &[&str],
) -> anyhow::Result<Output> {
    Command::new(coven)
        .args(args)
        .env("COVEN_HOME", coven_home)
        .env("COVEN_ENGINE_BIN", engine)
        .env("PATH", path)
        .output_serialized()
        .map_err(Into::into)
}

/// Like `run_coven`, but runs from `cwd` with extra env vars — for commands
/// that discover a git repository from the working directory.
fn run_coven_in(
    coven: &Path,
    coven_home: &Path,
    path: &OsString,
    cwd: &Path,
    envs: &[(&str, &str)],
    args: &[&str],
) -> anyhow::Result<Output> {
    let mut command = Command::new(coven);
    command
        .args(args)
        .env("COVEN_HOME", coven_home)
        .env("PATH", path)
        .current_dir(cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output_serialized().map_err(Into::into)
}

/// Parse a command's entire stdout as one JSON document. Fails when anything
/// besides the JSON document landed on stdout.
fn parse_stdout_json(label: &str, output: &Output) -> anyhow::Result<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.trim()).map_err(|error| {
        anyhow::anyhow!(
            "{label} stdout was not a single JSON document: {error}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn init_git_repo(repo: &Path) -> anyhow::Result<()> {
    let git = |args: &[&str]| -> anyhow::Result<()> {
        let output = Command::new("git")
            .args(args)
            .current_dir(repo)
            .output_serialized()?;
        anyhow::ensure!(
            output.status.success(),
            "git {args:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(&["init", "--initial-branch=main"])?;
    git(&[
        "-c",
        "user.name=Coven Smoke",
        "-c",
        "user.email=smoke@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--allow-empty",
        "-m",
        "init",
    ])?;
    Ok(())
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

fn assert_stderr_contains(label: &str, output: &Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "{label} stderr did not contain {needle:?}\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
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

fn assert_stdout_not_contains(label: &str, output: &Output, needle: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains(needle),
        "{label} stdout unexpectedly contained {needle:?}\nstdout:\n{stdout}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn bash_completion_opts<'a>(script: &'a str, case_label: &str) -> Option<Vec<&'a str>> {
    let marker = format!("{case_label})");
    let section = script.split_once(&marker)?.1;
    let opts_line = section
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("opts=\""))?;
    let opts = opts_line
        .strip_prefix("opts=\"")?
        .strip_suffix('"')?
        .split_whitespace()
        .collect();
    Some(opts)
}

fn prepend_path(fake_bin: &Path) -> OsString {
    let mut paths = vec![fake_bin.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(paths).expect("test PATH should be joinable")
}

fn parse_prefixed_json_line(label: &str, output: &Output, prefix: &str) -> anyhow::Result<Value> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{label} stdout did not contain {prefix:?}\nstdout:\n{stdout}\nstderr:\n{}",
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
    serde_json::from_str(line.trim()).map_err(|error| {
        anyhow::anyhow!(
            "{label} had invalid JSON after {prefix:?}: {error}\nstdout:\n{stdout}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn wait_for_child_exit_any_platform(child: &mut ChildGuard, label: &str) -> anyhow::Result<()> {
    wait_until(&format!("{label} exit"), || Ok(!child.is_running()?))
}

fn write_maintenance_participant_fake_codex(fake_bin: &Path) -> anyhow::Result<()> {
    let codex = fake_bin.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
set -eu
mode=""
for arg in "$@"; do
  case "$arg" in
    blocker|participant)
      mode="$arg"
      break
      ;;
  esac
done
case "$mode" in
  blocker)
    : "${COVEN_TEST_BLOCKER_READY:?}"
    : "${COVEN_TEST_RELEASE_BLOCKER:?}"
    : > "$COVEN_TEST_BLOCKER_READY"
    i=0
    while [ ! -f "$COVEN_TEST_RELEASE_BLOCKER" ] && [ "$i" -lt 200 ]; do
      i=$((i + 1))
      sleep 0.05
    done
    [ -f "$COVEN_TEST_RELEASE_BLOCKER" ]
    ;;
  participant)
    : "${COVEN_MAINTENANCE_PARTICIPANT:?}"
    : "${COVEN_TEST_COVEN_BIN:?}"
    : "${COVEN_TEST_ACQUISITION_FILE:?}"
    : "${COVEN_TEST_HELD_FILE:?}"
    : "${COVEN_TEST_PARTICIPANT_READY:?}"
    : "${COVEN_TEST_PARTICIPANT_GENERATION:?}"
    acquisition="$($COVEN_TEST_COVEN_BIN maintenance acquire in-session-owner --wait-ms 100 --json)"
    printf '%s\n' "$acquisition" > "$COVEN_TEST_ACQUISITION_FILE"
    owner_generation=$(printf '%s\n' "$acquisition" | python3 -c 'import json,sys; print(json.load(sys.stdin)["owner"]["generation"])')
    : > "$COVEN_TEST_PARTICIPANT_READY"
    i=0
    while [ ! -f "$COVEN_TEST_PARTICIPANT_GENERATION" ] && [ "$i" -lt 200 ]; do
      i=$((i + 1))
      sleep 0.05
    done
    [ -f "$COVEN_TEST_PARTICIPANT_GENERATION" ]
    target_generation=$(tr -d '\r\n' < "$COVEN_TEST_PARTICIPANT_GENERATION")
    if [ "$target_generation" = "self-only" ]; then
      target_generation="$owner_generation"
    fi
    [ "$target_generation" = "$owner_generation" ]
    i=0
    while [ "$i" -lt 200 ]; do
      held="$($COVEN_TEST_COVEN_BIN maintenance heartbeat in-session-owner "$target_generation" --json)"
      printf '%s\n' "$held" > "$COVEN_TEST_HELD_FILE"
      phase=$(printf '%s\n' "$held" | python3 -c 'import json,sys; print(json.load(sys.stdin)["owner"]["phase"])')
      if [ "$phase" = "held" ]; then
        $COVEN_TEST_COVEN_BIN maintenance release in-session-owner "$target_generation" >/dev/null
        printf 'participant-held:%s\n' "$held"
        exit 0
      fi
      i=$((i + 1))
      sleep 0.05
    done
    echo "participant timed out waiting for held" >&2
    exit 1
    ;;
  *)
    echo "unexpected fake codex mode: $mode" >&2
    exit 64
    ;;
esac
"#,
    )?;
    let mut permissions = fs::metadata(&codex)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&codex, permissions)?;
    Ok(())
}

fn write_fake_codex(fake_bin: &Path) -> anyhow::Result<()> {
    let codex = fake_bin.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
# Consume the options terminator like the real CLI: coven passes prompts
# behind `--` so dash-prefixed prompts stay positional.
if [ "$1" = "--" ]; then shift; fi
if [ "$*" = "hold-for-kill" ]; then
  printf 'fake codex ready for kill\n'
  exec sleep 300
fi
printf 'fake codex complete: %s\n' "$*"
"#,
    )?;
    let mut permissions = fs::metadata(&codex)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&codex, permissions)?;
    Ok(())
}

fn compile_unix_base_daemon_fixture(output: &Path) -> anyhow::Result<()> {
    let source =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unix_base_daemon.rs");
    let compile = Command::new("rustc")
        .args(["--edition=2021", "-o"])
        .arg(output)
        .arg(source)
        .output_serialized()?;
    assert_success("compile BASE daemon fixture", &compile);
    Ok(())
}

fn spawn_base_daemon(
    fixture: &Path,
    coven_home: &Path,
    reported_pid: &str,
    health_style: &str,
    relative_socket: bool,
) -> anyhow::Result<ChildGuard> {
    let mut command = Command::new(fixture);
    command
        .arg(coven_home)
        .arg("2026-08-16T12:00:00Z")
        .arg(reported_pid)
        .arg(health_style)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if relative_socket {
        command.env("COVEN_TEST_BASE_RECORDED_SOCKET", "relative");
    }
    ChildGuard::spawn(&mut command)
}

fn wait_for_base_daemon_status(coven_home: &Path, expected_pid: u32) -> anyhow::Result<()> {
    wait_until("BASE daemon status", || {
        let status_path = coven_home.join("daemon.json");
        if !status_path.exists() || !coven_home.join("coven.sock").exists() {
            return Ok(false);
        }
        let status: Value = serde_json::from_str(&fs::read_to_string(status_path)?)?;
        Ok(status["pid"].as_u64() == Some(u64::from(expected_pid)))
    })
}

#[cfg(target_os = "linux")]
fn wait_for_child_exit(child: &mut ChildGuard, label: &str) -> anyhow::Result<()> {
    wait_until(&format!("{label} exit"), || Ok(!child.is_running()?))
}

fn write_fake_copilot(fake_bin: &Path) -> anyhow::Result<()> {
    let copilot = fake_bin.join("copilot");
    fs::write(
        &copilot,
        "#!/bin/sh\nprintf 'fake copilot ledger output\\n'\n",
    )?;
    let mut permissions = fs::metadata(&copilot)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&copilot, permissions)?;
    Ok(())
}

#[test]
fn shutdown_descendant_pid_requires_a_complete_record() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let pid_file = temp.path().join("descendant.pid");
    assert_eq!(read_shutdown_descendant_pid(&pid_file)?, None);

    // Hold the producer at each intermediate state deterministically: shell
    // redirection creates the empty file before printf writes the PID record.
    let mut producer = fs::File::create(&pid_file)?;
    assert_eq!(read_shutdown_descendant_pid(&pid_file)?, None);
    producer.write_all(b"123")?;
    assert_eq!(read_shutdown_descendant_pid(&pid_file)?, None);
    producer.write_all(b"45\n")?;
    assert_eq!(read_shutdown_descendant_pid(&pid_file)?, Some(12345));
    Ok(())
}

fn wait_for_shutdown_descendant_pid(pid_file: &Path) -> anyhow::Result<u32> {
    let mut pid = None;
    wait_until("complete shutdown descendant PID record", || {
        pid = read_shutdown_descendant_pid(pid_file)?;
        Ok(pid.is_some())
    })?;
    pid.context("shutdown descendant PID was not published")
}

fn read_shutdown_descendant_pid(pid_file: &Path) -> anyhow::Result<Option<u32>> {
    let record = match fs::read_to_string(pid_file) {
        Ok(record) => record,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // printf's redirection exposes the file before its contents. Only the
    // terminating newline signals that the entire PID has been published.
    let Some(pid) = record.strip_suffix('\n') else {
        return Ok(None);
    };
    Ok(Some(pid.parse()?))
}

fn write_shutdown_fake_codex(fake_bin: &Path, pid_file: &Path) -> anyhow::Result<()> {
    let codex = fake_bin.join("codex");
    fs::write(
        &codex,
        format!(
            "#!/bin/sh\nsleep 300 </dev/null >/dev/null 2>&1 &\nprintf '%s\\n' \"$!\" > '{}'\nprintf 'fake codex ready for daemon shutdown\\n'\nwait\n",
            pid_file.display()
        ),
    )?;
    let mut permissions = fs::metadata(&codex)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&codex, permissions)?;
    Ok(())
}

fn write_fake_agy(fake_bin: &Path) -> anyhow::Result<()> {
    let agy = fake_bin.join("agy");
    fs::write(
        &agy,
        r#"#!/bin/sh
if [ -n "$FAKE_AGY_ARG_LOG" ]; then
  printf 'BEGIN\n' >> "$FAKE_AGY_ARG_LOG"
  for arg in "$@"; do
    printf '%s\n' "$arg" >> "$FAKE_AGY_ARG_LOG"
  done
fi

if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  if [ -n "$FAKE_AGY_SIGNED_OUT" ]; then
    exit 1
  fi
  exit 0
fi

if [ "$1" = "models" ]; then
  if [ -n "$FAKE_AGY_SIGNED_OUT" ]; then
    printf 'Fetching available models...\n' >&2
    printf 'Error: Please sign in to view available models. Launch the CLI without arguments to sign in.\n' >&2
    exit 1
  fi
  printf 'gemini-4-neon-xhigh           Gemini 4 Neon (XHigh)\n'
  printf 'gemini-4-neon-high            Gemini 4 Neon (High)\n'
  printf 'gemini-pro-orchestrator       Orchestrator (Carbon)\n'
  printf '...\n'
  exit 0
fi

case " $* " in
  *" stream-json "*)
    printf '%s\n' '{"event":"init","conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","init":{"cwd":"/workspace/project","tools":["ask_permission","run_command","write_to_file"],"permission_mode":"request-review"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","step_index":0,"state":"DONE","step_type":"user_input"}}'
    printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","step_index":4,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.07,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hello_headless_demo"},"output":"hello_headless_demo\r\n"}}}'
    printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","step_index":5,"state":"ACTIVE","step_type":"agent_response","text_delta":"It printed "}}'
    printf '%s\n' '{"event":"step_update","step_update":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","step_index":5,"state":"DONE","step_type":"agent_response","text_delta":"hello.","duration_seconds":6.28,"usage":{"input_tokens":10302,"output_tokens":582,"thinking_tokens":551,"cache_read_tokens":8113,"total_tokens":10884}}}'
    printf '%s\n' '{"event":"result","result":{"conversation_id":"edb1c8c1-50ba-4f3f-87eb-412d0e9d47c3","status":"SUCCESS","response":"It printed hello.","duration_seconds":6.88,"num_turns":1,"usage":{"input_tokens":10418,"output_tokens":589,"thinking_tokens":551,"cache_read_tokens":8113,"total_tokens":11007}}}'
    exit 0
    ;;
esac

printf 'fake agy reply\n'
"#,
    )?;
    let mut permissions = fs::metadata(&agy)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&agy, permissions)?;
    Ok(())
}

fn write_fake_grok(fake_bin: &Path) -> anyhow::Result<()> {
    let grok = fake_bin.join("grok");
    fs::write(
        &grok,
        r#"#!/bin/sh
if [ -n "$FAKE_GROK_ARG_LOG" ]; then
  printf 'BEGIN\n' >> "$FAKE_GROK_ARG_LOG"
  for arg in "$@"; do
    printf '%s\n' "$arg" >> "$FAKE_GROK_ARG_LOG"
  done
fi

printf 'fake grok reply\n'
"#,
    )?;
    let mut permissions = fs::metadata(&grok)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&grok, permissions)?;
    Ok(())
}

/// Doctor exits 1 when coven-code is missing, so doctor tests that expect a
/// healthy environment plant a fake alongside the fake harness.
fn write_fake_coven_code(fake_bin: &Path) -> anyhow::Result<()> {
    let coven_code = fake_bin.join("coven-code");
    fs::write(
        &coven_code,
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf 'coven-code 0.6.1\n'
elif [ "$1" = "auth" ] && [ "$2" = "status" ] && [ "$3" = "--json" ]; then
  printf '{"loggedIn":true}\n'
fi
exit 0
"#,
    )?;
    let mut permissions = fs::metadata(&coven_code)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&coven_code, permissions)?;
    Ok(())
}

fn wait_for_daemon_health(coven_home: &Path) -> anyhow::Result<()> {
    wait_until("daemon health", || {
        let socket = coven_home.join("coven.sock");
        if !socket.exists() {
            return Ok(false);
        }
        let (status, body) = unix_http_request(coven_home, "GET", "/health", None)?;
        Ok(status == 200 && body.contains(r#""ok":true"#))
    })
}

fn wait_for_daemon_identity(coven_home: &Path) -> anyhow::Result<Value> {
    let mut identity = None;
    wait_until("daemon status and health identity agreement", || {
        let status_path = coven_home.join("daemon.json");
        if !status_path.exists() || !coven_home.join("coven.sock").exists() {
            return Ok(false);
        }
        let status: Value = serde_json::from_str(&fs::read_to_string(status_path)?)?;
        let (http_status, body) = unix_http_request(coven_home, "GET", "/health", None)?;
        if http_status != 200 {
            return Ok(false);
        }
        let health: Value = serde_json::from_str(&body)?;
        let Some(daemon) = health.get("daemon") else {
            return Ok(false);
        };
        if daemon != &status {
            return Ok(false);
        }
        identity = Some(status);
        Ok(true)
    })?;
    identity.ok_or_else(|| anyhow::anyhow!("daemon identity was not captured"))
}

fn daemon_status_pid(coven_home: &Path) -> anyhow::Result<u64> {
    let status = fs::read_to_string(coven_home.join("daemon.json"))?;
    let status = serde_json::from_str::<Value>(&status)?;
    status
        .get("pid")
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("daemon status should include pid"))
}

fn pid_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status_serialized()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn launch_daemon_session(
    coven_home: &Path,
    project_root: &Path,
    harness: &str,
    prompt: &str,
    title: &str,
) -> anyhow::Result<String> {
    let body = json!({
        "projectRoot": project_root,
        "harness": harness,
        "prompt": prompt,
        "title": title
    })
    .to_string();
    let (status, response_body) = unix_http_request(coven_home, "POST", "/sessions", Some(&body))?;
    assert_eq!(
        status, 201,
        "unexpected session launch response: {response_body}"
    );
    Ok(serde_json::from_str::<Value>(&response_body)?
        .get("id")
        .and_then(Value::as_str)
        .expect("daemon response should include session id")
        .to_string())
}

fn wait_for_session_status(
    coven_home: &Path,
    session_id: &str,
    expected_status: &str,
) -> anyhow::Result<()> {
    let mut last_observed = None;
    wait_until(
        &format!("session {session_id} status {expected_status}"),
        || {
            let (_status, body) =
                unix_http_request(coven_home, "GET", &format!("/sessions/{session_id}"), None)?;
            let body = serde_json::from_str::<Value>(&body)?;
            last_observed = Some(body.to_string());
            Ok(body
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|status| status == expected_status))
        },
    )
    .with_context(|| {
        format!(
            "last observed session response: {}",
            last_observed.unwrap_or_else(|| "<none>".to_string())
        )
    })
}

fn wait_for_event_text(coven_home: &Path, session_id: &str, needle: &str) -> anyhow::Result<()> {
    wait_until(&format!("session {session_id} event {needle:?}"), || {
        let (_status, body) = unix_http_request(
            coven_home,
            "GET",
            &format!("/events?sessionId={session_id}"),
            None,
        )?;
        Ok(body.contains(needle))
    })
}

fn wait_until(
    label: &str,
    mut predicate: impl FnMut() -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut last_error = None;
    while Instant::now() < deadline {
        match predicate() {
            Ok(true) => return Ok(()),
            Ok(false) => {}
            Err(error) => last_error = Some(error),
        }
        thread::sleep(Duration::from_millis(100));
    }

    if let Some(error) = last_error {
        anyhow::bail!("timed out waiting for {label}; last error: {error}");
    }
    anyhow::bail!("timed out waiting for {label}")
}

fn unix_http_request(
    coven_home: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> anyhow::Result<(u16, String)> {
    unix_http_request_with_read_timeout(coven_home, method, path, body, None)
}

/// Half-closes a request to the daemon after its last byte. The daemon may
/// answer and close first; macOS then fails `shutdown` with `ENOTCONN` although
/// the response is still queued (coven#1641). Only that error is accepted, and
/// reading the response decides the outcome.
fn finish_daemon_request(stream: &UnixStream) -> std::io::Result<()> {
    match stream.shutdown(Shutdown::Write) {
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
        result => result,
    }
}

fn unix_http_request_with_read_timeout(
    coven_home: &Path,
    method: &str,
    path: &str,
    body: Option<&str>,
    read_timeout: Option<Duration>,
) -> anyhow::Result<(u16, String)> {
    let body = body.unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: coven\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut stream = UnixStream::connect(coven_home.join("coven.sock"))?;
    stream.set_read_timeout(read_timeout)?;
    stream.write_all(request.as_bytes())?;
    finish_daemon_request(&stream)?;

    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid HTTP response: {response}"))?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}
#[test]
fn reply_attribution_conformance_native_retention_requires_per_run_opt_in() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let (home, path) = reply_attribution_fixture(&root, "unused")?;
    fs::write(
        root.join("bin/claude"),
        r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'fixture 1.0.0'; exit 0; fi
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"draft-only"}]}}'
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"final answer"}],"metadata":"private-only"}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"final answer"}'
"#,
    )?;
    let coven = coven_bin();
    for retain in [false, true, false] {
        let mut args = vec!["run", "claude", "--stream-json", "--familiar", "nova"];
        if retain {
            args.push("--retain-final-reply");
        }
        args.extend(["--", "request-only"]);
        let output = run_coven_in(&coven, &home, &path, &root.join("project"), &[], &args)?;
        assert_success("stream", &output);
        assert_stdout_contains("stream", &output, "draft-only");
        let init: Value = serde_json::from_str(
            std::str::from_utf8(&output.stdout)?
                .lines()
                .next()
                .context("init")?,
        )?;
        let id = init["session_id"].as_str().context("session id")?;
        let list = run_coven(&coven, &home, &path, &["sessions", "events", id, "--json"])?;
        assert_success("events", &list);
        let result = parse_stdout_json("events", &list)?;
        let rows = result["events"].as_array().context("events")?;
        assert_eq!(rows.len(), if retain { 2 } else { 1 });
        assert_eq!(rows.last().unwrap()["kind"], "exit");
        if retain {
            assert_eq!(rows[0]["kind"], "output");
            let payload: Value =
                serde_json::from_str(rows[0]["payload_json"].as_str().context("payload")?)?;
            let frame: Value = serde_json::from_str(payload["data"].as_str().context("frame")?)?;
            assert_eq!(
                frame,
                json!({"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"final answer"}]}})
            );
        }
    }
    Ok(())
}

fn unix_http_request_with_headers(
    coven_home: &Path,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> anyhow::Result<(u16, Option<String>, String)> {
    let body = body.unwrap_or_default();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: coven\r\n");
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str(&format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    ));
    let mut stream = UnixStream::connect(coven_home.join("coven.sock"))?;
    stream.write_all(request.as_bytes())?;
    finish_daemon_request(&stream)?;

    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let (head, resp_body) = response
        .split_once("\r\n\r\n")
        .unwrap_or((response.as_str(), ""));
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|status| status.parse::<u16>().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid HTTP response: {response}"))?;
    let etag = head
        .lines()
        .find_map(|line| line.strip_prefix("ETag: "))
        .map(str::to_string);
    Ok((status, etag, resp_body.to_string()))
}

#[test]
fn session_poll_then_cli_list_preserves_store_after_daemon_stop() -> anyhow::Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().join("coven-home");
    let project_root = temp_dir.path().join("project");
    fs::create_dir_all(&project_root)?;
    let path = std::env::var_os("PATH").unwrap_or_default();
    let coven = coven_bin();
    let _daemon_guard = DaemonGuard {
        coven: coven.clone(),
        coven_home: coven_home.clone(),
        path: path.clone(),
    };

    let start = run_coven(&coven, &coven_home, &path, &["daemon", "start"])?;
    assert_success("daemon start for polling preservation", &start);
    let _identity = wait_for_daemon_identity(&coven_home)?;

    let (status_bare, etag_bare, _) =
        unix_http_request_with_headers(&coven_home, "GET", "/api/v1/sessions", &[], None)?;
    assert_eq!(status_bare, 200);
    let etag_bare = etag_bare.context("bare sessions GET must return ETag")?;

    let (status_bare_304, _, body_bare_304) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions",
        &[("If-None-Match", &etag_bare)],
        None,
    )?;
    assert_eq!(status_bare_304, 304);
    assert!(body_bare_304.is_empty());

    let (status_paged, etag_paged, _) =
        unix_http_request_with_headers(&coven_home, "GET", "/api/v1/sessions?limit=20", &[], None)?;
    assert_eq!(status_paged, 200);
    let etag_paged = etag_paged.context("paged sessions GET must return ETag")?;

    let (status_paged_304, _, _) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions?limit=20",
        &[("If-None-Match", &etag_paged)],
        None,
    )?;
    assert_eq!(status_paged_304, 304);

    // Separate CLI process reads the live store; daemon WAL/SHM locks must
    // remain intact so the CLI does not unlink sidecars out from under it.
    let first_cli = run_coven(&coven, &coven_home, &path, &["sessions", "--json", "--all"])?;
    assert_success("first separate CLI sessions list", &first_cli);
    assert!(
        coven_home.join("coven.sqlite3-wal").exists()
            && coven_home.join("coven.sqlite3-shm").exists(),
        "live daemon WAL and SHM sidecars must survive a separate CLI read after polling"
    );

    let mut expected_ids = Vec::new();
    for idx in 0..8 {
        let id = format!("smoke-poll-ext-{idx}");
        let payload = json!({
            "id": id,
            "projectRoot": project_root,
            "harness": "codex",
            "title": format!("external session {idx}")
        })
        .to_string();
        let (reg_status, _, reg_body) = unix_http_request_with_headers(
            &coven_home,
            "POST",
            "/api/v1/sessions/external",
            &[],
            Some(&payload),
        )?;
        assert_eq!(
            reg_status, 201,
            "external registration {idx} failed: {reg_body}"
        );
        expected_ids.push(id);
    }

    let (after_bare_status, after_bare_etag, after_bare_body) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions",
        &[("If-None-Match", &etag_bare)],
        None,
    )?;
    assert_eq!(after_bare_status, 200);
    let after_bare_etag = after_bare_etag.context("refreshed bare ETag")?;
    assert_ne!(after_bare_etag, etag_bare);
    for id in &expected_ids {
        assert!(
            after_bare_body.contains(id),
            "refreshed sessions response missing {id}"
        );
    }
    let (after_bare_304, _, _) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions",
        &[("If-None-Match", &after_bare_etag)],
        None,
    )?;
    assert_eq!(after_bare_304, 304);

    let (after_paged_status, after_paged_etag, _) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions?limit=20",
        &[("If-None-Match", &etag_paged)],
        None,
    )?;
    assert_eq!(after_paged_status, 200);
    let after_paged_etag = after_paged_etag.context("refreshed paged ETag")?;
    assert_ne!(after_paged_etag, etag_paged);
    let (after_paged_304, _, _) = unix_http_request_with_headers(
        &coven_home,
        "GET",
        "/api/v1/sessions?limit=20",
        &[("If-None-Match", &after_paged_etag)],
        None,
    )?;
    assert_eq!(after_paged_304, 304);

    let second_cli = run_coven(&coven, &coven_home, &path, &["sessions", "--json", "--all"])?;
    assert_success("second separate CLI sessions list", &second_cli);
    let listed = parse_stdout_json("second separate CLI sessions list", &second_cli)?;
    let listed_ids: Vec<&str> = listed["sessions"]
        .as_array()
        .context("CLI sessions --json must return a sessions array")?
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    for id in &expected_ids {
        assert!(
            listed_ids.contains(&id.as_str()),
            "second CLI list missing registered session {id}: {listed_ids:?}"
        );
    }

    let stop = run_coven(&coven, &coven_home, &path, &["daemon", "stop"])?;
    assert_success("daemon stop after polling and CLI reads", &stop);

    let conn = rusqlite::Connection::open_with_flags(
        coven_home.join("coven.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    assert_eq!(integrity, "ok", "stopped store failed integrity_check");
    let mut fk_stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let fk_errors = fk_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .count();
    assert_eq!(fk_errors, 0, "stopped store failed foreign_key_check");
    let mut id_stmt = conn.prepare("SELECT id FROM sessions")?;
    let persisted_ids: Vec<String> = id_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in &expected_ids {
        assert!(
            persisted_ids.contains(id),
            "stopped store missing registered session {id}: {persisted_ids:?}"
        );
    }
    Ok(())
}
