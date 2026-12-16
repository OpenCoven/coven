//! Exercise the shipped plugin launch configuration against the native MCP
//! process. The Unix journey also uses a real isolated daemon and a fixture
//! harness; no provider account or conversation is contacted.
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::Duration,
};

use anyhow::{Context, Result};
use serde_json::{json, Value};

fn coven_bin() -> PathBuf {
    // Also permits the same acceptance oracle to exercise a baseline or
    // packaged executable, without changing production code or test logic.
    std::env::var_os("COVEN_MCP_TEST_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_coven")))
}

struct Mcp {
    child: Child,
    input: ChildStdin,
    responses: Receiver<Result<Value>>,
    next_id: u64,
    reader: Option<thread::JoinHandle<()>>,
}

impl Mcp {
    fn start(home: &Path, user_home: &Path, path: &OsStr) -> Result<Self> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let manifest: Value = serde_json::from_slice(&std::fs::read(
            root.join("plugins/coven-familiars/mcp.json"),
        )?)?;
        let config = &manifest["mcpServers"]["coven-familiars"];
        anyhow::ensure!(config["type"] == "stdio", "plugin must launch stdio");
        anyhow::ensure!(config["command"] == "coven", "unexpected plugin executable");
        let args = config["args"]
            .as_array()
            .context("plugin args missing")?
            .iter()
            .map(|v| v.as_str().context("non-string plugin arg"))
            .collect::<Result<Vec<_>>>()?;
        let mut command = Command::new(coven_bin());
        command
            .env_clear()
            .env("PATH", path)
            .env("HOME", user_home)
            .env("USERPROFILE", user_home)
            .env("COVEN_HOME", home)
            .current_dir(user_home)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        #[cfg(windows)]
        if let Some(system_root) = std::env::var_os("SYSTEMROOT") {
            command.env("SYSTEMROOT", system_root);
        }
        let mut child = command.spawn()?;
        let input = child.stdin.take().context("missing stdin")?;
        let stdout = child.stdout.take().context("missing stdout")?;
        let (tx, responses) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let value = line
                    .map_err(anyhow::Error::from)
                    .and_then(|line| serde_json::from_str(&line).map_err(anyhow::Error::from));
                if tx.send(value).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            responses,
            next_id: 0,
            reader: Some(reader),
        })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        serde_json::to_writer(&mut self.input, message)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        // A hang guard, far above local IPC's request deadlines, not a latency
        // assertion. It turns a wedged child into an actionable test failure.
        let response = self.responses.recv_timeout(Duration::from_secs(120))??;
        anyhow::ensure!(response["jsonrpc"] == "2.0", "non-MCP stdout: {response}");
        anyhow::ensure!(response["id"] == id, "unexpected response: {response}");
        Ok(response)
    }

    fn initialize(&mut self) -> Result<()> {
        let response = self.request(
            "initialize",
            json!({
                "protocolVersion":"2024-11-05", "capabilities":{},
                "clientInfo":{"name":"coven-plugin-acceptance","version":"1"}
            }),
        )?;
        anyhow::ensure!(
            response["result"]["capabilities"]["tools"].is_object(),
            "{response}"
        );
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
    }

    fn tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let response = self.request("tools/call", json!({"name":name,"arguments":args}))?;
        anyhow::ensure!(response["error"].is_null(), "{response}");
        let result = response
            .get("result")
            .context("missing tool result")?
            .clone();
        // The text fallback and structured result must describe the same
        // outcome for clients supporting either representation.
        let text: Value = serde_json::from_str(
            result["content"][0]["text"]
                .as_str()
                .context("text result")?,
        )?;
        anyhow::ensure!(
            text == result["structuredContent"],
            "inconsistent tool output"
        );
        Ok(result)
    }

    #[cfg(unix)]
    fn ok_tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let result = self.tool(name, args)?;
        anyhow::ensure!(result["isError"] != true, "{name}: {result}");
        Ok(result["structuredContent"].clone())
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

#[test]
fn plugin_discovery_and_offline_inspection_do_not_create_coven_home() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("absent-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut client = Mcp::start(&home, temp.path(), &path)?;
    client.initialize()?;
    let tools = client.request("tools/list", json!({}))?;
    let names = tools["result"]["tools"]
        .as_array()
        .context("missing tools")?
        .iter()
        .map(|t| t["name"].as_str().unwrap_or(""))
        .collect::<Vec<_>>();
    assert!(names.contains(&"send_familiar_message"), "{tools}");
    assert!(names.contains(&"read_familiar_events"), "{tools}");
    let status = client.tool("coven_status", json!({}))?;
    assert_eq!(status["structuredContent"]["state"], "unavailable");
    let read = client.tool("get_familiar_conversation", json!({"familiar_id":"nova"}))?;
    assert_eq!(read["isError"], true);
    assert!(!home.exists(), "inspection created Coven state");
    Ok(())
}

#[test]
fn plugin_rejects_protocol_and_selector_misuse_without_initializing_state() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path().join("absent-home");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut client = Mcp::start(&home, temp.path(), &path)?;
    let early = client.request(
        "tools/call",
        json!({"name":"list_familiars","arguments":{}}),
    )?;
    assert!(early["error"].is_object(), "{early}");
    client.initialize()?;
    for (name, args) in [
        (
            "get_familiar_conversation",
            json!({"familiar_id":"nova/../../settings"}),
        ),
        ("get_familiar_conversation", json!({"familiar_id":"Nova"})),
        (
            "send_familiar_message",
            json!({"familiar_id":"nova","message":"hi"}),
        ),
        (
            "send_familiar_message",
            json!({"familiar_id":"nova","message":"hi","harness":"codex","project_root":temp.path(),"launchPolicy":{"permission":"full"}}),
        ),
        ("coven_status", json!({"socket":"/arbitrary/socket"})),
        ("reset_familiar", json!({"familiar_id":"nova"})),
    ] {
        let response = client.request("tools/call", json!({"name":name,"arguments":args}))?;
        assert!(
            response["error"].is_object() || response["result"]["isError"] == true,
            "{response}"
        );
    }
    // A notification has no request id and must never execute a tool. A
    // subsequent ping proves it was consumed without producing a response.
    client.send(&json!({"jsonrpc":"2.0","method":"tools/call","params":{
        "name":"send_familiar_message","arguments":{"familiar_id":"nova","message":"hi","harness":"codex","project_root":temp.path()}
    }}))?;
    let ping = client.request("ping", json!({}))?;
    assert!(ping["result"].is_object(), "{ping}");
    assert!(!home.exists(), "rejected request initialized state");
    Ok(())
}

#[cfg(unix)]
mod native {
    use super::*;
    use coven_client::{DaemonClient, DaemonEndpoint, ReadEndpoint};
    use std::{fs, os::unix::fs::PermissionsExt, time::Instant};

    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_daemon(home: &Path, root: &Path, path: &OsStr) -> Result<Daemon> {
        let mut daemon = Daemon(
            Command::new(coven_bin())
                .env_clear()
                .env("PATH", path)
                .env("HOME", root)
                .env("COVEN_HOME", home)
                .current_dir(root)
                .args(["daemon", "serve"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(root.join("daemon.log"))?)
                .spawn()?,
        );
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Ok(endpoint) = DaemonEndpoint::discover(home) {
                if DaemonClient::new(endpoint).health().is_ok() {
                    return Ok(daemon);
                }
            }
            anyhow::ensure!(
                daemon.0.try_wait()?.is_none(),
                "daemon exited: {}",
                fs::read_to_string(root.join("daemon.log"))?
            );
            anyhow::ensure!(Instant::now() < deadline, "daemon readiness timeout");
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_output(client: &mut Mcp, id: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut cursor = 0;
        let mut output = String::new();
        let mut clean_exit = false;
        loop {
            let page = client.ok_tool(
                "read_familiar_events",
                json!({
                    "familiar_id":"nova","session_id":id,"after_seq":cursor,"limit":2
                }),
            )?;
            for event in page["events"].as_array().context("missing events")? {
                let sequence = event["seq"].as_i64().context("missing seq")?;
                assert!(sequence > cursor, "cursor did not advance: {page}");
                cursor = sequence;
                let payload: Value = serde_json::from_str(
                    event["payload_json"].as_str().context("missing payload")?,
                )?;
                if event["kind"] == "exit" {
                    assert_eq!(payload["status"], "completed");
                    assert_eq!(payload["exitCode"], 0);
                    clean_exit = true;
                }
                if event["kind"] == "output" {
                    if let Some(data) = payload["data"].as_str() {
                        output.push_str(data);
                    }
                }
            }
            // A successful child exits, but its conversation remains reusable.
            if clean_exit && page["session_status"] == "idle" && page["has_more"] == false {
                assert!(
                    output.contains("FAMILIAR_FIXTURE_REPLY"),
                    "missing output: {page}; {output}"
                );
                return Ok(());
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "session failed to finish: {page}; {output}"
            );
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[test]
    fn real_daemon_chat_and_restart_preserve_native_conversation() -> Result<()> {
        const NATIVE: &str = "b5c84cac-58cd-44c5-991b-516ff2635ed9";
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
role = "Fixture"
description = "Isolated test familiar"
[[familiar]]
id = "kitty"
display_name = "Kitty"
role = "Fixture"
description = "Second isolated test familiar"
"#,
        )?;
        let executable = bin.join("codex");
        fs::write(
            &executable,
            format!(
                r#"#!/bin/sh
if [ "$1" = "--version" ]; then echo 'fixture 1.0.0'; exit 0; fi
record="$(dirname "$0")/../argv"
printf '%s\n' "$@" > "$record"
cat >/dev/null
printf 'session id: {NATIVE}\n' >&2
printf 'FAMILIAR_FIXTURE_REPLY\n'
"#
            ),
        )?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
        let path = std::env::join_paths([bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")])?;
        let daemon = start_daemon(&home, &root, &path)?;
        let mut client = Mcp::start(&home, &root, &path)?;
        client.initialize()?;
        let roster = client.ok_tool("list_familiars", json!({}))?;
        assert!(roster.to_string().contains("nova"), "{roster}");
        let conversation =
            client.ok_tool("get_familiar_conversation", json!({"familiar_id":"nova"}))?;
        assert_eq!(conversation["state"], "not_started");
        let unknown = client.tool(
            "send_familiar_message",
            json!({
                "familiar_id":"ghost","message":"hello","harness":"codex","project_root":project
            }),
        )?;
        assert_eq!(unknown["isError"], true);
        assert!(
            !root.join("argv").exists(),
            "unknown familiar launched a runtime"
        );
        let prompt = "hello; $(touch must-not-exist)\nnew line";
        let first = client.ok_tool(
            "send_familiar_message",
            json!({
                "familiar_id":"nova","message":prompt,"harness":"codex","project_root":project
            }),
        )?;
        assert_eq!(first["state"], "accepted");
        assert_eq!(first["reply_state"], "pending");
        assert_eq!(first["scope"], "familiar:nova:main");
        let first_id = first["session_id"].as_str().context("missing session id")?;
        wait_for_output(&mut client, first_id)?;
        assert!(!project.join("must-not-exist").exists());
        let mismatched = client.tool(
            "read_familiar_events",
            json!({
                "familiar_id":"kitty","session_id":first_id,"after_seq":0
            }),
        )?;
        assert_eq!(mismatched["isError"], true, "cross-familiar output leaked");
        let conversation =
            client.ok_tool("get_familiar_conversation", json!({"familiar_id":"nova"}))?;
        assert!(conversation.to_string().contains(NATIVE), "{conversation}");
        drop(daemon);
        let _restarted = start_daemon(&home, &root, &path)?;
        let second = client.ok_tool("send_familiar_message", json!({
            "familiar_id":"nova","message":"second turn","harness":"codex","project_root":project
        }))?;
        let second_id = second["session_id"]
            .as_str()
            .context("missing second session")?;
        assert_ne!(first_id, second_id);
        assert_eq!(second["main_session"]["conversationId"], NATIVE);
        wait_for_output(&mut client, second_id)?;
        let argv = fs::read_to_string(root.join("argv"))?;
        assert!(
            argv.lines()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|pair| pair == ["resume", NATIVE]),
            "native resume not used: {argv}"
        );
        let sessions: Value = DaemonClient::new(DaemonEndpoint::discover(&home)?).get_json(
            ReadEndpoint::Sessions {
                limit: Some(20),
                cursor: None,
                include_archived: false,
            },
        )?;
        assert_eq!(
            sessions["sessions"]
                .as_array()
                .context("session page")?
                .len(),
            2,
            "unexpected launches: {sessions}"
        );
        Ok(())
    }
}
