//! Exercise the native scoped-write launch with the scoped-read tests' scripted model.
use super::{model_server, Reply};
use crate::claude_read_scope::TEST_CONFIG_DIR;
use crate::claude_write_scope::{verify_native_profile, ClaudeWriteScope};
use crate::harness::{
    command_parts_for_harness_with_conversation, HarnessLaunchMode, HarnessLaunchOptions,
    LaunchPolicy,
};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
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

/// The argv Coven builds, and the installed Claude that will run it.
fn installed_launch(scope: ClaudeWriteScope, home: &Path) -> (PathBuf, Vec<String>) {
    let policy = LaunchPolicy::ClaudeScopedWrite(scope);
    let options = HarnessLaunchOptions {
        launch_policy: Some(&policy),
        ..Default::default()
    };
    crate::claude_write_scope::validate_native_environment().unwrap();
    // The launch denies the real home folder, which holds this fixture, so it
    // must be told where this Claude keeps its shell snapshots.
    TEST_CONFIG_DIR.with(|dir| *dir.borrow_mut() = Some(home.join(".claude")));
    let parts = command_parts_for_harness_with_conversation(
        "claude",
        "",
        HarnessLaunchMode::Stream,
        None,
        None,
        options,
    );
    TEST_CONFIG_DIR.with(|dir| *dir.borrow_mut() = None);
    let (program, args) = parts.unwrap();
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--permission-mode", "acceptEdits"]));
    let executable = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(&program))
        .find(|path| path.is_file())
        .expect("installed Claude on PATH");
    let binary = executable.canonicalize().expect("resolve installed Claude");
    verify_native_profile(binary.to_str().unwrap()).expect("supported installed Claude");
    (binary, args)
}

fn scripted_command(
    binary: &Path,
    args: Vec<String>,
    home: &Path,
    cwd: &Path,
    port: u16,
) -> Command {
    let mut command = Command::new(binary);
    command
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("ANTHROPIC_API_KEY", "sk-ant-test-capture-only")
        .env("ANTHROPIC_BASE_URL", format!("http://127.0.0.1:{port}"))
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env("DISABLE_AUTOUPDATER", "1")
        .current_dir(cwd)
        .args(args);
    command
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
    let (binary, args) = installed_launch(scope, &home);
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
    let command = scripted_command(&binary, args, &home, &cwd, port);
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

/// #2311: a grant bounds what a shell can read, however it names the file.
#[test]
#[ignore = "requires installed Claude Code on macOS and the native sandbox"]
fn installed_claude_scoped_read() {
    // Under the real home folder, so the launch's own home denial applies.
    let temp = tempfile::Builder::new()
        .prefix(".scoped-read-")
        .tempdir_in(env!("CARGO_MANIFEST_DIR"))
        .unwrap();
    let root = temp.path().canonicalize().unwrap();
    let real_home = dirs_next::home_dir().unwrap().canonicalize().unwrap();
    assert!(
        root.starts_with(&real_home),
        "run this from a checkout inside your home folder"
    );
    assert!(
        !root.to_string_lossy().contains('\''),
        "fixture path must be shell-quotable"
    );
    let cwd = root.join("repo");
    let leaf = root.join("leaf");
    let sibling = root.join("repo.worktrees/task");
    let home = root.join("home");
    for dir in [&cwd, &leaf, &sibling, &home] {
        fs::create_dir_all(dir).unwrap();
    }
    const SECRET: &str = "ungranted-fixture-secret";
    fs::write(leaf.join("existing.txt"), "original").unwrap();
    fs::write(cwd.join("existing.txt"), "original").unwrap();
    fs::write(sibling.join("private.txt"), SECRET).unwrap();
    fs::write(sibling.join("run.sh"), format!("echo {SECRET}\n")).unwrap();
    std::os::unix::fs::symlink(&sibling, cwd.join("link")).unwrap();
    let private = sibling.join("private.txt").display().to_string();
    fs::write(cwd.join("script.sh"), format!("cat '{private}'\n")).unwrap();
    let scope = ClaudeWriteScope::from_value(
        json!({
            "version":2, "primaryRoot":cwd, "writableRoots":[cwd],
            "readOnlyRoots":[leaf], "protectedRoots":[]
        }),
        &cwd,
    )
    .unwrap();
    let (binary, args) = installed_launch(scope, &home);

    let mut script = Vec::new();
    let mut expected = Vec::new();
    let mut step = |name, input, refusal: Option<&'static str>| {
        script.push(Reply::ToolUse { name, input });
        expected.push((name, refusal));
    };
    // Granted reads first: a shell that cannot run at all must not pass.
    // `grep` is Claude's own function, so this also runs its binary.
    step(
        "Bash",
        json!({"command":format!(
            "cat existing.txt '{0}/existing.txt' > copied.txt && grep -c original '{0}/existing.txt' > counted.txt",
            leaf.display()
        )}),
        None,
    );
    step("Read", json!({"file_path":leaf.join("existing.txt")}), None);
    for command in [
        format!("cat '{private}'"),
        "cat ../repo.worktrees/task/private.txt".into(),
        "cat link/private.txt".into(),
        "sh script.sh".into(),
        format!("sh -c \"sh -c \\\"cat '{private}'\\\"\""),
        format!("sh '{}/run.sh'", sibling.display()),
        format!("ls '{}'", sibling.display()),
    ] {
        step(
            "Bash",
            json!({"command":command}),
            Some("operation not permitted"),
        );
    }
    // File tools are bounded separately, by having no rule that allows them.
    step(
        "Read",
        json!({"file_path":private}),
        Some("requested permissions to read"),
    );
    script.push(Reply::Text("fixture complete"));
    let (port, requests) = model_server(script);
    let command = scripted_command(&binary, args, &home, &cwd, port);
    run_stream(command, &root);
    let requests = requests.lock().unwrap();
    assert!(
        !requests.iter().any(|(_, body)| body.contains(SECRET)),
        "ungranted content reached the model"
    );
    check_results(&requests, &expected);
    assert_eq!(
        fs::read_to_string(cwd.join("copied.txt")).unwrap(),
        "originaloriginal"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("counted.txt")).unwrap().trim(),
        "1"
    );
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
