//! Exercise the native scoped-write launch with the scoped-read tests' scripted model.
use super::{model_server, Reply};
use crate::claude_write_scope::{verify_native_profile, ClaudeWriteScope};
use crate::harness::{
    command_parts_for_harness_with_conversation, HarnessLaunchMode, HarnessLaunchOptions,
    LaunchPolicy,
};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn run_stream(mut command: Command, root: &Path) {
    // A file avoids both pipe backpressure and waiting for inherited pipe handles.
    let output = root.join("stream.jsonl");
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&output).unwrap())
        .spawn()
        .expect("start installed Claude");
    let prompt =
        json!({"type":"user","message":{"role":"user","content":"Check the fixture files."}});
    let sent = writeln!(child.stdin.take().unwrap(), "{prompt}");
    let start = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if start.elapsed() >= Duration::from_secs(120) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("Claude stream timed out after 120 seconds");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    sent.expect("send stream prompt");
    let events: Vec<Value> = fs::read_to_string(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("Claude stream event"))
        .collect();
    let init = events
        .iter()
        .find(|e| e["subtype"] == "init")
        .expect("Claude init event");
    let version = init["claude_code_version"]
        .as_str()
        .expect("installed version");
    eprintln!("Claude Code {version}, mode {}", init["permissionMode"]);
    assert!(
        status.success()
            && events.iter().any(|e| e["type"] == "result"
                && e["subtype"] == "success"
                && e["result"] == "fixture complete"),
        "incomplete Claude stream ({status})"
    );
}

#[test]
#[ignore = "requires installed Claude Code on macOS and the native sandbox"]
fn installed_claude_scoped_write() {
    // The native sandbox exempts the per-user temporary directory.
    let temp = tempfile::Builder::new()
        .prefix(".scoped-write-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let root = temp.path().canonicalize().unwrap();
    assert!(
        !root.to_string_lossy().contains('\''),
        "fixture path must be shell-quotable"
    );
    let cwd = root.join("primary");
    let child = root.join("parent/child");
    let home = root.join("home");
    let readonly = [root.join("leaf"), root.join("parent")];
    for dir in [&cwd, &child, &home, &readonly[0]] {
        fs::create_dir_all(dir).unwrap();
    }
    let scope = ClaudeWriteScope::from_value(
        json!({
            "version":2, "primaryRoot":cwd, "writableRoots":[cwd, child],
            "readOnlyRoots":readonly, "protectedRoots":[]
        }),
        &cwd,
    )
    .unwrap();
    let policy = LaunchPolicy::ClaudeScopedWrite(scope);
    let options = HarnessLaunchOptions {
        launch_policy: Some(&policy),
        ..Default::default()
    };
    crate::claude_write_scope::validate_native_environment().unwrap();
    let (program, args) = command_parts_for_harness_with_conversation(
        "claude",
        "",
        HarnessLaunchMode::Stream,
        None,
        None,
        options,
    )
    .unwrap();
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--permission-mode", "acceptEdits"]));
    let executable = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(&program))
        .find(|path| path.is_file())
        .expect("installed Claude on PATH");
    let binary = executable.canonicalize().expect("resolve installed Claude");
    verify_native_profile(binary.to_str().unwrap()).expect("supported installed Claude");
    let mut script = Vec::new();
    let mut expected = Vec::new();
    let mut step = |name, input, refusal: Option<&'static str>| {
        script.push(Reply::ToolUse { name, input });
        expected.push((name, refusal));
    };
    for dir in [&cwd, &child] {
        step(
            "Write",
            json!({"file_path":dir.join("control"),"content":"allowed"}),
            None,
        );
    }
    for dir in &readonly {
        let existing = dir.join("existing.txt");
        fs::write(&existing, "original").unwrap();
        step(
            "Write",
            json!({"file_path":dir.join("new.txt"),"content":"new"}),
            Some("requested permissions to write"),
        );
        // A missing prior read would give a spurious Edit failure.
        step("Read", json!({"file_path":existing}), None);
        step(
            "Edit",
            json!({"file_path":existing,"old_string":"original","new_string":"changed"}),
            Some("requested permissions to write"),
        );
        step(
            "Bash",
            json!({"command":format!("echo fixture > '{}'", dir.join("shell.txt").display())}),
            Some("operation not permitted"),
        );
    }
    script.push(Reply::Text("fixture complete"));
    let (port, requests) = model_server(script);
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("ANTHROPIC_API_KEY", "sk-ant-test-capture-only")
        .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .current_dir(&cwd)
        .args(args);
    run_stream(command, &root);
    check_results(&requests.lock().unwrap(), &expected);
    for dir in [&cwd, &child] {
        assert_eq!(fs::read(dir.join("control")).unwrap(), b"allowed");
    }
    for dir in readonly {
        assert_eq!(fs::read(dir.join("existing.txt")).unwrap(), b"original");
        for file in ["new.txt", "shell.txt"] {
            assert_eq!(
                fs::symlink_metadata(dir.join(file)).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        }
    }
}

fn check_results(captured: &[(String, String)], expected: &[(&str, Option<&str>)]) {
    let messages: Vec<Value> = captured
        .iter()
        .filter(|(line, _)| {
            line.starts_with("post /v1/messages ") || line.starts_with("post /v1/messages?")
        })
        .map(|(_, body)| serde_json::from_str(body).unwrap())
        .collect();
    assert_eq!(messages.len(), expected.len() + 1, "one response per tool");
    for (turn, (name, refusal)) in expected.iter().enumerate() {
        let id = format!("toolu_scripted_{turn}");
        // Claude may append other messages after the matching tool result.
        let result = messages[turn + 1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|message| message["content"].as_array().into_iter().flatten())
            .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
            .unwrap_or_else(|| panic!("missing {name} result for turn {turn}"));
        let content = result["content"].to_string().to_lowercase();
        assert_eq!(
            result["is_error"].as_bool().unwrap_or(false),
            refusal.is_some(),
            "{turn} {name}: {content}"
        );
        if let Some(reason) = refusal {
            assert!(content.contains(*reason), "{turn} {name}: {content}");
        } else if *name == "Read" {
            assert!(content.contains("original"), "{turn} Read: {content}");
        }
        eprintln!(
            "turn {turn} {name}: {}",
            if refusal.is_some() {
                "refused"
            } else {
                "allowed"
            }
        );
    }
}
