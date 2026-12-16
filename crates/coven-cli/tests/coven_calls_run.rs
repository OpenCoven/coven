//! `coven run --caller-familiar` records a Coven Call the way a daemon launch
//! does, announces it once on the stream, and closes it when the run ends
//! (#1914). Every test is hermetic: fake harnesses on `PATH`, a temporary
//! `COVEN_HOME` and a temporary project directory.
#![cfg(unix)]

#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

const FAMILIARS: &str = r#"[[familiar]]
id = "cody"
display_name = "Cody"
role = "Code"
description = "Builds and debugs."

[[familiar]]
id = "sage"
display_name = "Sage"
role = "Research"
description = "Reads and synthesizes."
"#;

/// A stream-capable harness: one assistant frame, then the given exit code.
const CLAUDE: &str = r#"#!/bin/sh
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"The answer is 42."}]},"session_id":"native-id","stop_reason":"end_turn"}'
exit "${FAKE_EXIT:-0}"
"#;

/// The Codex one-shot JSON protocol, which Coven bridges without storing
/// output events.
const CODEX: &str = r#"#!/bin/sh
printf '%s\n' '{"type":"thread.started","thread_id":"thread-1"}'
printf '%s\n' '{"type":"turn.started"}'
printf '%s\n' '{"type":"item.completed","item":{"id":"item-1","type":"agent_message","text":"Codex says done."}}'
printf '%s\n' '{"type":"turn.completed"}'
"#;

/// A harness with no machine protocol: plain text on a PTY.
const PLAIN: &str = "#!/bin/sh\nprintf 'plain text reply\\n'\n";

const PLAIN_MANIFEST: &str = r#"{
  "adapters": [{
    "id": "fakepty",
    "label": "Fake PTY",
    "executable": "fake-pty",
    "interactive_prompt_prefix_args": [],
    "non_interactive_prompt_prefix_args": [],
    "install_hint": "test fixture",
    "system_prompt_flag": null
  }]
}"#;

struct Fixture {
    _dir: tempfile::TempDir,
    coven_home: PathBuf,
    project: PathBuf,
    manifest: PathBuf,
    path: OsString,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let coven_home = dir.path().join("coven-home");
        let project = dir.path().join("project");
        let bin = dir.path().join("bin");
        for folder in [&coven_home, &project, &bin] {
            fs::create_dir_all(folder).expect("fixture folder");
        }
        fs::write(coven_home.join("familiars.toml"), FAMILIARS).expect("familiars.toml");
        for (name, script) in [("claude", CLAUDE), ("codex", CODEX), ("fake-pty", PLAIN)] {
            let file = bin.join(name);
            fs::write(&file, script).expect("fake harness");
            let mut permissions = fs::metadata(&file).expect("stat").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&file, permissions).expect("chmod");
        }
        let manifest = dir.path().join("adapters.json");
        fs::write(&manifest, PLAIN_MANIFEST).expect("adapter manifest");
        let path = std::env::join_paths(
            std::iter::once(bin).chain(
                std::env::var_os("PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            ),
        )
        .expect("PATH");
        Self {
            _dir: dir,
            coven_home,
            project,
            manifest,
            path,
        }
    }

    fn coven(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
        command
            .args(args)
            .current_dir(&self.project)
            .env("COVEN_HOME", &self.coven_home)
            .env("COVEN_HARNESS_ADAPTER_MANIFEST", &self.manifest)
            .env("PATH", &self.path);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.coven(args).output_serialized().expect("spawn coven")
    }

    /// The ledger as a reader sees it.
    fn calls(&self) -> Vec<Value> {
        let out = self.run(&["calls", "--json"]);
        assert!(
            out.status.success(),
            "coven calls --json: {}",
            text(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).expect("calls JSON");
        body["calls"].as_array().expect("calls array").clone()
    }

    fn sessions(&self) -> Vec<Value> {
        let out = self.run(&["sessions", "--all", "--json"]);
        assert!(
            out.status.success(),
            "coven sessions: {}",
            text(&out.stderr)
        );
        let body: Value = serde_json::from_slice(&out.stdout).expect("sessions JSON");
        body.as_array()
            .or_else(|| body["sessions"].as_array())
            .expect("sessions array")
            .clone()
    }
}

/// The compatibility copy, as a program that reads only the file sees it. A
/// status a reader derives from the session cannot pass for a closed call.
fn stored_calls(fixture: &Fixture) -> Vec<Value> {
    let raw = fs::read_to_string(fixture.coven_home.join("cave-coven-calls.json"))
        .expect("the ledger file");
    let ledger: Value = serde_json::from_str(&raw).expect("ledger JSON");
    ledger["calls"].as_array().expect("calls array").clone()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn frames(out: &Output) -> Vec<Value> {
    text(&out.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line:?}"))
        })
        .collect()
}

fn of_type<'a>(frames: &'a [Value], kind: &str) -> Vec<&'a Value> {
    frames
        .iter()
        .filter(|frame| frame["type"] == kind)
        .collect()
}

#[test]
fn a_streamed_run_announces_its_call_once_and_closes_it_with_the_reply() {
    let fixture = Fixture::new();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "summarize the release notes",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let frames = frames(&out);
    let session_id = frames[0]["session_id"].as_str().expect("init session id");
    let announced = of_type(&frames, "coven_call");
    assert_eq!(announced.len(), 1, "exactly one call event: {frames:?}");
    let event = announced[0];
    assert_eq!(event["session_id"], session_id);
    assert_eq!(event["caller_familiar_id"], "cody");
    assert_eq!(event["callee_familiar_id"], "sage");
    assert_eq!(event["parent_session_id"], Value::Null);
    let call_id = event["call_id"].as_str().expect("call id");
    let position = |kind: &str| frames.iter().position(|frame| frame["type"] == kind);
    assert!(
        position("coven_call") < position("assistant"),
        "the call is announced before the harness speaks: {frames:?}"
    );

    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let call = &calls[0];
    assert_eq!(call["id"], call_id);
    assert_eq!(call["callerFamiliarId"], "cody");
    assert_eq!(call["calleeFamiliarId"], "sage");
    assert_eq!(call["sessionId"], session_id);
    assert_eq!(call["request"], "summarize the release notes");
    assert_eq!(call["status"], "completed");
    assert!(call["endedAt"].is_string(), "{call}");
    assert_eq!(call["artifact"], "The answer is 42.");
    assert!(
        call.get("statusSource").is_none(),
        "the ledger itself must hold the outcome: {call}"
    );
}

#[test]
fn a_failed_run_closes_its_call_as_failed() {
    let fixture = Fixture::new();

    let out = fixture
        .coven(&[
            "run",
            "claude",
            "--stream-json",
            "--familiar",
            "sage",
            "--caller-familiar",
            "cody",
            "--",
            "try it",
        ])
        .env("FAKE_EXIT", "3")
        .output_serialized()
        .expect("spawn coven");

    assert!(!out.status.success());
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["status"], "failed");
    assert!(calls[0]["endedAt"].is_string());
    assert!(calls[0].get("statusSource").is_none(), "{}", calls[0]);
}

#[test]
fn a_codex_run_hands_its_reply_to_the_call_directly() {
    let fixture = Fixture::new();

    let out = fixture.run(&[
        "run",
        "codex",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "do the thing",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert_eq!(of_type(&frames(&out), "coven_call").len(), 1);
    let calls = fixture.calls();
    assert_eq!(calls[0]["status"], "completed");
    assert_eq!(calls[0]["artifact"], "Codex says done.");
    assert!(calls[0].get("statusSource").is_none(), "{}", calls[0]);
}

#[test]
fn a_plain_text_run_closes_its_call_without_a_result() {
    let fixture = Fixture::new();

    let out = fixture.run(&[
        "run",
        "fakepty",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "ping",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let calls = fixture.calls();
    assert_eq!(calls[0]["status"], "completed");
    assert!(
        calls[0].get("artifact").is_none(),
        "plain output reports no assistant text: {}",
        calls[0]
    );
    assert!(calls[0].get("statusSource").is_none(), "{}", calls[0]);
}

#[test]
fn an_unstreamed_run_prints_the_call_id_and_closes_the_call() {
    let fixture = Fixture::new();

    let out = fixture.run(&[
        "run",
        "fakepty",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "ping",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let call_id = calls[0]["id"].as_str().expect("call id");
    let stdout = text(&out.stdout);
    assert!(
        stdout.contains(&format!("  call:    {call_id}")),
        "the call id is printed with the session: {stdout}"
    );
    assert_eq!(calls[0]["status"], "completed");
    assert!(calls[0].get("statusSource").is_none(), "{}", calls[0]);
}

#[test]
fn a_parent_session_is_recorded_and_announced() {
    let fixture = Fixture::new();
    let parent = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "cody",
        "--",
        "hi",
    ]);
    assert!(parent.status.success(), "stderr: {}", text(&parent.stderr));
    let parent_id = frames(&parent)[0]["session_id"]
        .as_str()
        .expect("parent session id")
        .to_string();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--parent-session",
        &parent_id,
        "--",
        "take this over",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let frames = frames(&out);
    assert_eq!(
        of_type(&frames, "coven_call")[0]["parent_session_id"],
        parent_id.as_str()
    );
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "an ordinary run records no call: {calls:?}");
    assert_eq!(calls[0]["parentSessionId"], parent_id.as_str());
}

#[test]
fn continuing_a_familiar_session_rejects_a_different_call_callee() {
    let fixture = Fixture::new();
    let original = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--",
        "start",
    ]);
    assert!(
        original.status.success(),
        "stderr: {}",
        text(&original.stderr)
    );
    let session_id = frames(&original)[0]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let sessions_before = fixture.sessions().len();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--continue",
        &session_id,
        "--familiar",
        "cody",
        "--caller-familiar",
        "sage",
        "--",
        "continue",
    ]);

    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("(continue_familiar_mismatch)"),
        "{}",
        text(&out.stderr)
    );
    assert!(text(&out.stdout).trim().is_empty());
    assert_eq!(fixture.sessions().len(), sessions_before);
    assert!(fixture.calls().is_empty());
}

#[test]
fn continuing_with_the_same_familiar_records_the_call_to_that_familiar() {
    let fixture = Fixture::new();
    let original = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--",
        "start",
    ]);
    assert!(
        original.status.success(),
        "stderr: {}",
        text(&original.stderr)
    );
    let session_id = frames(&original)[0]["session_id"]
        .as_str()
        .expect("session id")
        .to_string();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--continue",
        &session_id,
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "continue",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    let out_frames = frames(&out);
    let announced = of_type(&out_frames, "coven_call");
    assert_eq!(announced.len(), 1, "{out_frames:?}");
    assert_eq!(announced[0]["caller_familiar_id"], "cody");
    assert_eq!(announced[0]["callee_familiar_id"], "sage");
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["calleeFamiliarId"], "sage");
    let continued_session = out_frames[0]["session_id"]
        .as_str()
        .expect("continued session id")
        .to_string();
    assert_eq!(calls[0]["sessionId"], continued_session);
}

#[test]
fn a_run_without_a_caller_records_no_call_and_announces_none() {
    let fixture = Fixture::new();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--",
        "hi",
    ]);

    assert!(out.status.success(), "stderr: {}", text(&out.stderr));
    assert!(of_type(&frames(&out), "coven_call").is_empty());
    assert!(fixture.calls().is_empty());
}

/// Each refusal names a stable code, launches nothing and records nothing.
fn assert_rejected(fixture: &Fixture, args: &[&str], code: &str) {
    let sessions_before = fixture.sessions().len();
    let mut full = vec!["run", "claude", "--stream-json"];
    full.extend_from_slice(args);
    full.extend_from_slice(&["--", "do it"]);

    let out = fixture.run(&full);

    let stderr = text(&out.stderr);
    assert!(!out.status.success(), "`{args:?}` must be refused");
    assert!(
        stderr.contains(&format!("({code})")),
        "`{args:?}` must be refused with `{code}`: {stderr}"
    );
    assert!(
        text(&out.stdout).trim().is_empty(),
        "a refused run starts no stream: {}",
        text(&out.stdout)
    );
    assert_eq!(
        fixture.sessions().len(),
        sessions_before,
        "a refused run creates no session"
    );
    assert!(fixture.calls().is_empty(), "a refused run records no call");
}

#[test]
fn a_caller_without_a_callee_is_refused() {
    let fixture = Fixture::new();
    assert_rejected(
        &fixture,
        &["--caller-familiar", "cody"],
        "caller_familiar_requires_familiar",
    );
}

#[test]
fn a_familiar_calling_itself_is_refused() {
    let fixture = Fixture::new();
    assert_rejected(
        &fixture,
        &["--familiar", "sage", "--caller-familiar", "sage"],
        "caller_familiar_is_callee",
    );
}

#[test]
fn an_unknown_caller_is_refused() {
    let fixture = Fixture::new();
    assert_rejected(
        &fixture,
        &["--familiar", "sage", "--caller-familiar", "nobody"],
        "unknown_caller_familiar",
    );
}

#[test]
fn an_unknown_callee_is_refused() {
    let fixture = Fixture::new();
    assert_rejected(
        &fixture,
        &["--familiar", "nobody", "--caller-familiar", "cody"],
        "unknown_familiar",
    );
}

#[test]
fn an_unknown_parent_session_is_refused() {
    let fixture = Fixture::new();
    assert_rejected(
        &fixture,
        &[
            "--familiar",
            "sage",
            "--caller-familiar",
            "cody",
            "--parent-session",
            "no-such-session",
        ],
        "unknown_parent_session",
    );
}

#[test]
fn a_parent_session_of_another_familiar_is_refused() {
    let fixture = Fixture::new();
    // The parent belongs to sage, but cody is named as the caller.
    let parent = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--",
        "hi",
    ]);
    assert!(parent.status.success(), "stderr: {}", text(&parent.stderr));
    let parent_id = frames(&parent)[0]["session_id"]
        .as_str()
        .expect("parent session id")
        .to_string();
    let sessions_before = fixture.sessions().len();

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--parent-session",
        &parent_id,
        "--",
        "do it",
    ]);

    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("(parent_session_familiar_mismatch)"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(fixture.sessions().len(), sessions_before);
    assert!(fixture.calls().is_empty());
}

#[test]
fn a_parent_session_needs_a_caller_and_a_call_needs_a_launch() {
    let fixture = Fixture::new();
    for args in [
        vec![
            "run",
            "claude",
            "--familiar",
            "sage",
            "--parent-session",
            "x",
            "--",
            "hi",
        ],
        vec![
            "run",
            "claude",
            "--detach",
            "--familiar",
            "sage",
            "--caller-familiar",
            "cody",
            "--",
            "hi",
        ],
    ] {
        let out = fixture.run(&args);
        assert!(!out.status.success(), "`{args:?}` must be a usage error");
        assert!(fixture.calls().is_empty());
        assert!(fixture.sessions().is_empty());
    }
}

/// A run that stops with an error after its call was recorded still ends
/// both the session and the call. Here the reader goes away while the run is
/// writing a frame too large for the pipe to hold, so that write fails.
#[test]
fn a_run_that_stops_with_an_error_after_recording_its_call_closes_it_as_failed() {
    let fixture = Fixture::new();
    // Larger than a pipe's capacity: the `user` frame that echoes the prompt
    // cannot be written until a reader drains it.
    let prompt = "x".repeat(100_000);
    let mut child = fixture
        .coven(&[
            "run",
            "codex",
            "--stream-json",
            "--familiar",
            "sage",
            "--caller-familiar",
            "cody",
            "--",
            &prompt,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .expect("spawn coven");

    let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut line = String::new();
    loop {
        line.clear();
        let read = stdout.read_line(&mut line).expect("read a frame");
        assert_ne!(read, 0, "the run announced no call before its stdout ended");
        if line.contains(r#""type":"coven_call""#) {
            break;
        }
    }
    drop(stdout);
    let out = child.wait_with_output().expect("wait for coven");

    assert!(!out.status.success(), "{}", text(&out.stderr));
    let calls = stored_calls(&fixture);
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["status"], "failed", "{}", calls[0]);
    assert!(calls[0]["endedAt"].is_string(), "{}", calls[0]);
    let sessions = fixture.sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["status"], "failed", "{}", sessions[0]);
}

/// The ledger cannot be written, so the call cannot be recorded. The session
/// already exists and the stream has begun: both are ended properly, and the
/// harness is never started.
#[test]
fn a_call_that_cannot_be_recorded_ends_the_stream_and_the_session() {
    let fixture = Fixture::new();
    // Create the store, then make it refuse new calls.
    assert!(fixture.sessions().is_empty());
    rusqlite::Connection::open(fixture.coven_home.join("coven.sqlite3"))
        .and_then(|store| {
            store.execute_batch(
                "CREATE TRIGGER refuse_calls BEFORE INSERT ON coven_calls
                 BEGIN SELECT RAISE(ABORT, 'fixture refusal'); END;",
            )
        })
        .expect("trigger");

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "try it",
    ]);

    assert!(!out.status.success());
    assert!(
        text(&out.stderr).contains("(call_record_failed)"),
        "{}",
        text(&out.stderr)
    );
    let frames = frames(&out);
    assert!(of_type(&frames, "coven_call").is_empty(), "{frames:?}");
    assert!(
        of_type(&frames, "assistant").is_empty(),
        "the harness ran: {frames:?}"
    );
    let results = of_type(&frames, "result");
    assert_eq!(
        results.len(),
        1,
        "a begun stream ends with a result: {frames:?}"
    );
    assert_eq!(results[0]["is_error"], true, "{}", results[0]);
    assert_eq!(frames.last().expect("frames")["type"], "result");
    let sessions = fixture.sessions();
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["status"], "failed", "{}", sessions[0]);
}

/// A damaged copy is another program's problem to see, not a reason to
/// refuse work: the store holds the call.
#[test]
fn a_damaged_copy_is_a_warning_and_the_call_is_still_recorded() {
    let fixture = Fixture::new();
    let copy = fixture.coven_home.join("cave-coven-calls.json");
    fs::write(&copy, "{ not json").expect("damaged copy");

    let out = fixture.run(&[
        "run",
        "claude",
        "--stream-json",
        "--familiar",
        "sage",
        "--caller-familiar",
        "cody",
        "--",
        "try it",
    ]);

    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(
        text(&out.stderr).contains("its copy in cave-coven-calls.json was not updated"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(&copy).expect("damaged copy"),
        "{ not json"
    );

    fs::remove_file(&copy).expect("remove the damaged copy");
    let calls = fixture.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["status"], "completed", "{}", calls[0]);
}

#[test]
fn several_processes_record_and_close_calls_without_losing_one() {
    const RUNS: usize = 6;
    let fixture = Fixture::new();
    // One call from before, so every process also meets a file to import.
    fs::write(
        fixture.coven_home.join("cave-coven-calls.json"),
        r#"{"version":1,"calls":[{"id":"old-1","callerFamiliarId":"cody","calleeFamiliarId":"sage","request":"Old","status":"running","createdAt":"2026-12-06T10:00:00.000Z"}]}"#,
    )
    .expect("existing copy");

    std::thread::scope(|scope| {
        for _ in 0..RUNS {
            scope.spawn(|| {
                let out = fixture.run(&[
                    "run",
                    "claude",
                    "--stream-json",
                    "--familiar",
                    "sage",
                    "--caller-familiar",
                    "cody",
                    "--",
                    "try it",
                ]);
                assert!(out.status.success(), "{}", text(&out.stderr));
            });
        }
    });

    let listed = fixture.calls();
    assert_eq!(listed.len(), RUNS + 1, "{listed:?}");
    assert_eq!(listed[0]["id"], "old-1");
    for call in &listed[1..] {
        assert_eq!(call["status"], "completed", "{call}");
    }
    assert_eq!(stored_calls(&fixture), listed, "the copy holds every call");
}
