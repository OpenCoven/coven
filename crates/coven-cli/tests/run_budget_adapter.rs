//! Consumer behavior at the real CLI/process boundary. Real-engine history
//! and side effects are qualified separately with the loopback model fixture.
#![cfg(unix)]

use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output, Stdio};

const CAPS: &str = r#"{"engine_contract_version":1,"run_budget_version":1,"flag":"--max-turns","minimum":1,"maximum":4294967295,"default":10,"exhausted_outcome":"turn_budget_exhausted","one_shot_exhausted_exit_code":1,"stream_eof_exit_code":0}"#;

struct Fixture(tempfile::TempDir);

/// Serializes process creation in this test binary (#1814).
///
/// On macOS, std creates each pipe with `pipe()` and sets close-on-exec in a
/// second call, and `posix_spawn` runs without `POSIX_SPAWN_CLOEXEC_DEFAULT`.
/// With 15 tests spawning `coven` at once, a sibling spawn could land between
/// those calls and inherit another test's pipe end. A leaked stdout read end
/// kept `a_parsed_one_shot_receipt_survives_stdout_disconnect`'s "closed"
/// pipe writable, so `coven` exited successfully. Holding one lock across
/// `spawn()` only, where std creates and seals the pipes, closes that window
/// while the tests still run in parallel.
static SPAWN: std::sync::Mutex<()> = std::sync::Mutex::new(());

trait SerializedSpawn {
    fn spawn_serialized(&mut self) -> std::io::Result<std::process::Child>;
    fn output_serialized(&mut self) -> std::io::Result<Output>;
}

impl SerializedSpawn for Command {
    fn spawn_serialized(&mut self) -> std::io::Result<std::process::Child> {
        let _spawning = SPAWN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.spawn()
    }

    /// `output()` with its defaults (stdin null, stdout and stderr piped),
    /// spawned under the lock and waited on outside it.
    fn output_serialized(&mut self) -> std::io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_serialized()?
            .wait_with_output()
    }
}

/// Opt-in evidence for #1814: set `RUN_BUDGET_COVEN_FD_LOG` to a file path.
///
/// `coven` gives its engine only stdio (it closes everything else before
/// exec), so a pipe leaked between tests can only be seen in the `coven`
/// processes this binary starts. On macOS, std creates a pipe with `pipe()`
/// and sets close-on-exec afterwards, and spawns without
/// `POSIX_SPAWN_CLOEXEC_DEFAULT`, so a sibling test's concurrent spawn can
/// inherit a pipe end. This shim records each `coven` child's inherited
/// descriptors (fd, kind, inode) and then execs the real binary unchanged.
/// Without the variable, tests launch `coven` directly, as before.
const FD_LOG: &str = "RUN_BUDGET_COVEN_FD_LOG";
const FD_SHIM: &str = r#"import os,sys,stat
log,exe=sys.argv[1],sys.argv[2]
fds=[]
for fd in range(3,256):
 try: st=os.fstat(fd)
 except OSError: continue
 kind='fifo' if stat.S_ISFIFO(st.st_mode) else 'sock' if stat.S_ISSOCK(st.st_mode) else 'reg' if stat.S_ISREG(st.st_mode) else oct(st.st_mode)
 fds.append('%d:%s:%d' % (fd,kind,st.st_ino))
line='child pid=%d args=%s fds=%s\n' % (os.getpid(),'/'.join(sys.argv[3:5]),','.join(fds))
out=os.open(log,os.O_WRONLY|os.O_APPEND|os.O_CREAT|os.O_CLOEXEC,0o644)
os.write(out,line.encode()); os.close(out)
os.execv(exe,[exe]+sys.argv[3:])
"#;

/// Record the inode of a pipe end this test owns, so a leak of it into a
/// sibling `coven` can be matched in the log.
fn log_owned_pipe(label: &str, end: &impl std::os::fd::AsFd) {
    use std::io::Write as _;
    use std::os::unix::fs::MetadataExt as _;
    let Some(path) = std::env::var_os(FD_LOG) else {
        return;
    };
    let ino = end
        .as_fd()
        .try_clone_to_owned()
        .map(fs::File::from)
        .and_then(|file| file.metadata())
        .map_or(0, |meta| meta.ino());
    let test = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned();
    let line = format!("owner test={test} pipe={label} ino={ino}\n");
    if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = log.write_all(line.as_bytes());
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let engine = root.path().join("engine");
        fs::write(
            &engine,
            r#"#!/bin/sh
if [ "$#" -eq 1 ]; then
    case "$1" in
        --version) printf '%s\n' '0.9.1'; exit 0 ;;
        --run-budget-capabilities)
            : > capability-checked
            caps='{}'
            if [ "${TEST_BUDGET_CAPS+x}" = x ]; then caps=$TEST_BUDGET_CAPS; fi
            printf '%s\n' "$caps"
            exit 0 ;;
    esac
fi
exec /usr/bin/python3 ./engine-work.py "$@"
"#,
        )
        .unwrap();
        fs::write(root.path().join("engine-work.py"), r#"import sys,os,json,pathlib,time
pathlib.Path('argv.json').write_text(json.dumps(sys.argv[1:]))
limit = int(sys.argv[sys.argv.index('--max-turns')+1]) if '--max-turns' in sys.argv else 10
sid = 'engine-session'
if os.environ.get('TEST_ECHO_SESSION'):
 for flag in ('--session-id','--resume'):
  if flag in sys.argv: sid = sys.argv[sys.argv.index(flag)+1]
print(json.dumps({'type':'system','subtype':'init','session_id':sid,'run_budget_version':1,'turn_budget':{'max_turns':limit,'source':'explicit'}}),flush=True)
print(json.dumps({'type':'text_delta','text':'fixture output'}),flush=True)
if os.environ.get('TEST_RESULT_GATE'):
 pathlib.Path('ready').touch()
 deadline=time.monotonic() + 30
 while not pathlib.Path('release').exists():
  if time.monotonic()>deadline:sys.exit(64)
  time.sleep(.01)
normal = {'type':'result','subtype':'success','is_error':False,'session_id':sid,'run_budget_version':1,'num_turns':1,'turn_budget':{'max_turns':limit,'source':'explicit','consumed':1},'continuation':{'session_id':sid,'resumable':True}}
if os.environ.get('TEST_LEGACY_RESULT'):
 normal = {'type':'result','subtype':'success','is_error':False,'session_id':sid,'num_turns':1}
print(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)))
sys.exit(int(os.environ.get('TEST_ENGINE_EXIT','0')))
"#).unwrap();
        fs::set_permissions(engine, fs::Permissions::from_mode(0o755)).unwrap();
        Self(root)
    }

    fn command(&self) -> Command {
        let mut c = match std::env::var_os(FD_LOG) {
            Some(log) => {
                let mut shim = Command::new("/usr/bin/python3");
                shim.args(["-I", "-S", "-c", FD_SHIM])
                    .arg(log)
                    .arg(env!("CARGO_BIN_EXE_coven"));
                shim
            }
            None => Command::new(env!("CARGO_BIN_EXE_coven")),
        };
        c.env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.0.path().join("home"))
            .env("COVEN_HOME", self.0.path().join("state"))
            .env("COVEN_ENGINE_BIN", self.0.path().join("engine"))
            .env("TEST_BUDGET_CAPS", CAPS)
            .current_dir(self.0.path());
        c
    }

    fn args(&self) -> Vec<String> {
        serde_json::from_slice(&fs::read(self.0.path().join("argv.json")).unwrap()).unwrap()
    }
}

fn frames(o: &Output) -> Vec<Value> {
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect()
}

#[test]
fn delegated_engine_stream_records_text_delta_as_call_artifact() {
    let f = Fixture::new();
    let state = f.0.path().join("state");
    fs::create_dir_all(&state).unwrap();
    fs::write(
        state.join("familiars.toml"),
        "[[familiar]]\nid = \"cody\"\ndisplay_name = \"Cody\"\nrole = \"Code\"\ndescription = \"Builds.\"\n\
         [[familiar]]\nid = \"sage\"\ndisplay_name = \"Sage\"\nrole = \"Research\"\ndescription = \"Reads.\"\n",
    )
    .unwrap();
    let output = f
        .command()
        .args([
            "run",
            "coven-code",
            "--stream-json",
            "--familiar",
            "sage",
            "--caller-familiar",
            "cody",
            "--",
            "work",
        ])
        .output_serialized()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let ledger: Value =
        serde_json::from_slice(&fs::read(state.join("cave-coven-calls.json")).unwrap()).unwrap();
    assert_eq!(ledger["calls"][0]["status"], "completed");
    assert_eq!(ledger["calls"][0]["artifact"], "fixture output");
}

#[test]
fn transcript_prefill_and_ignored_frames_do_not_require_query_receipts() {
    use std::io::Write;
    let prefill = json!({"role":"assistant","content":"prefill ".repeat(1024)});
    for (prefix, suffix, resumable) in [
        (format!("{prefill}\n"), String::new(), true),
        (
            "{\"type\":\"control_request\",\"request\":{}}\n{\"type\":\"user\",\"message\":{\"content\":\"  \"}}\n".into(),
            "{\"type\":\"control_response\"}\n".into(),
            true,
        ),
        (String::new(), format!("{prefill}\n"), false),
        (String::new(), "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"\"},{\"type\":\"text\",\"text\":\"\"}]}}\n".into(), false),
        (String::new(), "{\"type\":\"user\",\"message\":".into(), false),
    ] {
        let f = Fixture::new();
        let engine = f.0.path().join("engine-work.py");
        let source = fs::read_to_string(&engine).unwrap().replace(
            "print(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)))",
            "sys.stdin.read()\nprint(json.dumps(normal),flush=True)",
        );
        fs::write(engine, source).unwrap();
        let mut child = f.command()
            .args(["run", "coven-code", "--max-turns", "12", "--stream-json", "--stream-json-input", "--", "work"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn_serialized().unwrap();
        let input = format!("{prefix}{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"work\"}}}}\n{suffix}");
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        let all = frames(&output);
        let last = all.last().unwrap();
        if resumable {
            assert!(output.status.success(), "{output:?}");
            assert_eq!(last["continuation"]["resumable"], true, "{output:?}");
        } else {
            assert!(!output.status.success(), "{output:?}");
            assert!(last.get("continuation").is_none(), "{output:?}");
        }
    }
}

#[test]
fn later_streamed_input_needs_its_own_saved_result_before_continuation() {
    use std::io::Write;
    for (complete, exit) in [(false, 0), (false, 7), (true, 0)] {
        let f = Fixture::new();
        let engine = f.0.path().join("engine-work.py");
        let complete_python = if complete { "True" } else { "False" };
        let source = fs::read_to_string(&engine).unwrap().replace(
            "print(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)))",
            &format!(
                "sys.stdin.readline()\nprint(json.dumps(normal),flush=True)\nsys.stdin.readline()\npathlib.Path('later-effect').write_text('performed')\nprint(json.dumps({{'type':'text_delta','text':'later partial work'}}),flush=True)\nif {complete_python}: print(json.dumps(normal),flush=True)\n"
            ),
        );
        fs::write(engine, source).unwrap();
        let mut child = f
            .command()
            .env("TEST_ENGINE_EXIT", exit.to_string())
            .args([
                "run",
                "coven-code",
                "--max-turns",
                "12",
                "--stream-json",
                "--stream-json-input",
                "--",
                "work",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_serialized()
            .unwrap();
        let input = format!("{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{}\"}}}}\n{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"second\"}}}}\n", "x".repeat(8192));
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert_eq!(
            fs::read_to_string(f.0.path().join("later-effect")).unwrap(),
            "performed"
        );
        let all = frames(&output);
        let last = all.last().unwrap();
        if complete {
            assert_eq!(last["continuation"]["resumable"], exit == 0, "{output:?}");
        } else {
            assert!(last.get("continuation").is_none(), "{output:?}");
            assert!(last.get("outcome").is_none(), "{output:?}");
        }
        if !complete {
            assert_eq!(last["is_error"], true, "{output:?}");
            fs::remove_file(f.0.path().join("argv.json")).unwrap();
            let resumed = f
                .command()
                .args([
                    "run",
                    "coven-code",
                    "--continue",
                    last["session_id"].as_str().unwrap(),
                    "--max-turns",
                    "12",
                    "--",
                    "resume",
                ])
                .output_serialized()
                .unwrap();
            assert!(!resumed.status.success(), "{resumed:?}");
            assert!(!f.0.path().join("argv.json").exists());
        }
    }
}

#[test]
fn a_fresh_budgeted_history_is_pending_before_other_aliases_can_resume_it() {
    use std::io::{BufRead, BufReader, Read};
    let f = Fixture::new();
    let mut child = f
        .command()
        .env("TEST_RESULT_GATE", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "work",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    if first.is_empty() {
        let o = child.wait_with_output().unwrap();
        panic!(
            "first frame missing: status={} stderr={}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let init: Value = serde_json::from_str(&first).unwrap();
    let resumed = f
        .command()
        .args([
            "run",
            "coven-code",
            "--continue",
            init["session_id"].as_str().unwrap(),
            "--",
            "do not replay unfinished work",
        ])
        .output_serialized()
        .unwrap();
    fs::write(f.0.path().join("release"), "").unwrap();
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    let _settled = child.wait_with_output().unwrap();
    assert!(!resumed.status.success(), "{resumed:?}");
    assert!(
        String::from_utf8_lossy(&resumed.stderr)
            .contains("Another run of this engine history is still running"),
        "{resumed:?}"
    );
}

/// Runs `coven run coven-code <args>` with a result that waits, then ends
/// `coven` with `signal` before any receipt: SIGTERM is Stop on Unix, SIGKILL
/// stands in for the job kill that stops a run on Windows. Returns the
/// ledger id from the first frame.
fn end_a_run_without_a_receipt(f: &Fixture, args: &[&str], signal: i32) -> String {
    use std::io::{BufRead, BufReader};
    let mut child = f
        .command()
        .env("TEST_RESULT_GATE", "1")
        .env("TEST_ECHO_SESSION", "1")
        .args(["run", "coven-code", "--max-turns", "12", "--stream-json"])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    let mut first = String::new();
    BufReader::new(child.stdout.as_mut().unwrap())
        .read_line(&mut first)
        .unwrap();
    if first.is_empty() {
        let o = child.wait_with_output().unwrap();
        panic!(
            "engine did not enter work: status={} stderr={}",
            o.status,
            String::from_utf8_lossy(&o.stderr)
        );
    }
    let ready = f.0.path().join("ready");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the engine never started"
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    // SAFETY: signals a child this test spawned and has not yet reaped.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
    let ended = child.wait_with_output().unwrap();
    assert!(!ended.status.success(), "{ended:?}");
    // Lets an engine orphaned by SIGKILL exit; its result has no reader.
    fs::write(f.0.path().join("release"), "").unwrap();
    let _ = fs::remove_file(f.0.path().join("ready"));
    let init: Value = serde_json::from_str(&first).unwrap();
    init["session_id"].as_str().unwrap().to_owned()
}

#[test]
fn a_run_that_ended_without_a_receipt_leaves_its_history_continuable() {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let f = Fixture::new();
        let first = f
            .command()
            .args([
                "run",
                "coven-code",
                "--max-turns",
                "12",
                "--stream-json",
                "--",
                "first",
            ])
            .output_serialized()
            .unwrap();
        assert!(first.status.success(), "{first:?}");
        let values = frames(&first);
        let older = values.last().unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        end_a_run_without_a_receipt(&f, &["--continue", &older, "--", "stopped"], signal);
        let _ = fs::remove_file(f.0.path().join("release"));
        let store = f.0.path().join("state").join("coven.sqlite3");
        let count = |sql: &str| -> i64 {
            rusqlite::Connection::open(&store)
                .unwrap()
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        };
        let pending = "SELECT COUNT(*) FROM engine_continuations
            WHERE engine_session_id = 'engine-session' AND resumable = 0";
        assert_eq!(
            count(pending),
            1,
            "signal {signal}: the stopped run left its reservation"
        );
        for (attempt, budget) in [(1, true), (2, false)] {
            let _ = fs::remove_file(f.0.path().join("argv.json"));
            let mut next = f.command();
            next.args(["run", "coven-code", "--continue", &older]);
            if budget {
                next.args(["--max-turns", "12", "--stream-json"]);
            }
            let next = next
                .args(["--", "after the stop"])
                .output_serialized()
                .unwrap();
            assert!(
                next.status.success(),
                "signal {signal}, attempt {attempt}: {next:?}"
            );
            assert!(
                f.0.path().join("argv.json").exists(),
                "signal {signal}, attempt {attempt}: the engine never ran"
            );
        }
        let recovered = "SELECT COUNT(*) FROM events WHERE kind = 'engine_continuation_recovered'";
        assert_eq!(
            count(recovered),
            1,
            "signal {signal}: only the first start recovers"
        );
        let running = "SELECT COUNT(*) FROM sessions WHERE status = 'running'";
        assert_eq!(
            count(running),
            0,
            "signal {signal}: a killed owner is left running"
        );
        assert_eq!(
            count(pending),
            0,
            "signal {signal}: the later runs confirmed their saves"
        );
    }
}

#[test]
fn explicit_budget_is_forwarded_before_prompt_and_declared_to_consumers() {
    let f = Fixture::new();
    let listed = f
        .command()
        .args(["adapter", "list", "--json"])
        .output_serialized()
        .unwrap();
    let list: Value = serde_json::from_slice(&listed.stdout).unwrap();
    let engine = list
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["id"] == "coven-code")
        .unwrap();
    assert_eq!(engine["run_budget"]["version"], 1);
    let o = f
        .command()
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "--max-turns 999 is prompt data",
        ])
        .output_serialized()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let args = f.args();
    let at = args.iter().position(|x| x == "--max-turns").unwrap();
    assert_eq!(args[at + 1], "12");
    assert!(at < args.iter().position(|x| x == "--").unwrap());
    assert_eq!(args.last().unwrap(), "--max-turns 999 is prompt data");
}

#[test]
fn invalid_and_unsupported_budgets_never_launch_work() {
    for value in ["0", "-1", "no", "4294967296"] {
        let f = Fixture::new();
        let o = f
            .command()
            .args(["run", "coven-code", "--max-turns", value, "--", "hello"])
            .output_serialized()
            .unwrap();
        assert!(!o.status.success());
        assert!(!f.0.path().join("argv.json").exists());
    }
    let f = Fixture::new();
    let o = f
        .command()
        .env("TEST_BUDGET_CAPS", "{}")
        .args(["run", "coven-code", "--max-turns", "12", "--", "hello"])
        .output_serialized()
        .unwrap();
    assert!(!o.status.success());
    assert!(
        f.0.path().join("capability-checked").exists(),
        "The resolved engine must be probed: {o:?}"
    );
    assert!(!f.0.path().join("argv.json").exists());
}

#[test]
fn late_capability_output_refuses_budgeted_work() {
    let f = Fixture::new();
    let engine = f.0.path().join("engine");
    fs::rename(&engine, f.0.path().join("normal-engine")).unwrap();
    fs::write(
        &engine,
        r#"#!/bin/sh
if [ "$#" -eq 1 ] && [ "$1" = --run-budget-capabilities ]; then
    : > delayed-probe-entered
    sleep 5
fi
exec ./normal-engine "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(engine, fs::Permissions::from_mode(0o755)).unwrap();
    let output = f
        .command()
        .args(["run", "coven-code", "--max-turns", "12", "--", "hello"])
        .output_serialized()
        .unwrap();
    assert!(
        f.0.path().join("delayed-probe-entered").exists(),
        "{output:?}"
    );
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("Engine run-budget v1 capability is unavailable"),
        "{output:?}"
    );
    assert!(!f.0.path().join("argv.json").exists(), "{output:?}");
}

#[test]
fn typed_exhaustion_survives_successful_stream_process_exit() {
    use std::io::Write;
    let f = Fixture::new();
    let engine = f.0.path().join("engine-work.py");
    let source = fs::read_to_string(&engine).unwrap().replace(
        "print(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)))",
        "sys.stdin.readline()\nprint(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)),flush=True)",
    );
    fs::write(engine, source).unwrap();
    let receipt = json!({"type":"result","subtype":"error_during_execution","is_error":true,"outcome":"turn_budget_exhausted","run_budget_version":1,"session_id":"engine-session","num_turns":10,"turn_budget":{"max_turns":10,"source":"explicit","consumed":10},"continuation":{"session_id":"engine-session","resumable":true},"error":"unfinished"});
    let mut child = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "10",
            "--stream-json",
            "--stream-json-input",
            "--",
            "hello",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    let all = frames(&o);
    let last = all
        .last()
        .unwrap_or_else(|| panic!("missing terminal frame: {o:?}"));
    assert_eq!(last["outcome"], "turn_budget_exhausted", "{o:?}");
    assert_eq!(last["is_error"], true);
    assert_eq!(last["turn_budget"]["consumed"], 10);
    assert_eq!(last["continuation"]["session_id"], "engine-session");
    assert_ne!(last["session_id"], "engine-session");
}

#[test]
fn process_failure_cannot_be_erased_by_a_successful_budget_receipt() {
    let f = Fixture::new();
    let receipt = json!({"type":"result","subtype":"success","is_error":false,"run_budget_version":1,"session_id":"engine-session","num_turns":2,"turn_budget":{"max_turns":12,"source":"explicit","consumed":2},"continuation":{"session_id":"engine-session","resumable":true}});
    let o = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .env("TEST_ENGINE_EXIT", "7")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "hello",
        ])
        .output_serialized()
        .unwrap();
    assert_eq!(o.status.code(), Some(7));
    assert!(!fs::read_dir(f.0.path().join("state"))
        .unwrap()
        .any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("direct-session-")));
    assert_eq!(
        frames(&o).last().map(|v| &v["is_error"]),
        Some(&json!(true)),
        "{o:?}"
    );
}

#[test]
fn streamed_provider_failure_stays_distinct_from_unconfirmed_query_history() {
    use std::io::Write;
    let f = Fixture::new();
    let engine = f.0.path().join("engine-work.py");
    let source = fs::read_to_string(&engine).unwrap().replace(
        "print(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)))",
        "sys.stdin.readline()\nprint(os.environ.get('TEST_BUDGET_RESULT',json.dumps(normal)),flush=True)",
    );
    fs::write(engine, source).unwrap();
    let receipt = json!({"type":"result","is_error":true,"error":"Authentication failed","run_budget_version":1,"session_id":"engine-session","num_turns":1,"turn_budget":{"max_turns":12,"source":"explicit","consumed":1},"continuation":{"session_id":"engine-session","resumable":true}});
    let mut child = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .env("TEST_ENGINE_EXIT", "7")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--stream-json-input",
            "--",
            "hello",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let all = frames(&output);
    let last = all.last().unwrap();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(last["error"], "Authentication failed");
    assert_eq!(last["continuation"]["resumable"], false);
    assert!(last.get("outcome").is_none());
}

#[test]
fn continuation_uses_persisted_engine_identity_instead_of_ledger_identity() {
    let f = Fixture::new();
    let receipt = json!({"type":"result","subtype":"success","is_error":false,"run_budget_version":1,"session_id":"engine-session","num_turns":2,"turn_budget":{"max_turns":12,"source":"explicit","consumed":2},"continuation":{"session_id":"engine-session","resumable":true}});
    let o = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "hello",
        ])
        .output_serialized()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let all = frames(&o);
    let ledger = all.last().unwrap()["session_id"].as_str().unwrap();
    assert_ne!(ledger, "engine-session");
    let resumed = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--continue",
            ledger,
            "--",
            "continue",
        ])
        .output_serialized()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let args = f.args();
    let at = args.iter().position(|x| x == "--resume").unwrap();
    assert_eq!(args[at + 1], "engine-session");
}

#[test]
fn one_shot_budget_success_accepts_the_existing_engine_result_envelope() {
    let f = Fixture::new();
    // Observed from the real PR498 one-shot process after eleven rounds.
    let receipt = json!({"type":"result","session_id":"engine-session","num_turns":11,"run_budget_version":1,"turn_budget":{"max_turns":12,"source":"explicit","consumed":11},"continuation":{"session_id":"engine-session","resumable":true},"cost_usd":0.00099,"usage":{"input_tokens":1,"output_tokens":1}});
    let o = f
        .command()
        .env("TEST_BUDGET_RESULT", receipt.to_string())
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "hello",
        ])
        .output_serialized()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let all = frames(&o);
    let last = all.last().unwrap();
    assert_eq!(last["is_error"], false);
    assert_eq!(last["turn_budget"]["consumed"], 11);
}

#[test]
fn a_negotiated_budget_requires_a_matching_applied_receipt() {
    for receipt in [
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"engine-session"}),
        json!({"type":"result","subtype":"success","is_error":false,"session_id":"engine-session","num_turns":1,"run_budget_version":1,"turn_budget":{"max_turns":10,"source":"default","consumed":1},"continuation":{"session_id":"engine-session","resumable":true}}),
    ] {
        let f = Fixture::new();
        let o = f
            .command()
            .env("TEST_BUDGET_RESULT", receipt.to_string())
            .args([
                "run",
                "coven-code",
                "--max-turns",
                "12",
                "--stream-json",
                "--",
                "hello",
            ])
            .output_serialized()
            .unwrap();
        assert_eq!(
            frames(&o).last().map(|v| &v["is_error"]),
            Some(&json!(true)),
            "{o:?}"
        );
    }
}

#[test]
fn ordinary_budget_run_renders_text_and_retains_engine_continuity() {
    let f = Fixture::new();
    let first = f
        .command()
        .args(["run", "coven-code", "--max-turns", "12", "--", "hello"])
        .output_serialized()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    let stdout = String::from_utf8_lossy(&first.stdout);
    assert!(stdout.contains("fixture output"));
    assert!(
        !stdout.contains("\"type\""),
        "Human output must not contain machine protocol: {first:?}"
    );
    let o = f
        .command()
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--continue",
            "--",
            "again",
        ])
        .output_serialized()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let args = f.args();
    let at = args.iter().position(|x| x == "--resume").unwrap();
    assert_eq!(args[at + 1], "engine-session");
}

#[test]
fn a_newer_unconfirmed_save_blocks_every_older_engine_alias() {
    for ordinary in [false, true] {
        let f = Fixture::new();
        let first = f
            .command()
            .args([
                "run",
                "coven-code",
                "--max-turns",
                "12",
                "--stream-json",
                "--",
                "first",
            ])
            .output_serialized()
            .unwrap();
        assert!(first.status.success(), "{first:?}");
        let values = frames(&first);
        let older = values.last().unwrap()["session_id"].as_str().unwrap();
        let receipt = if ordinary {
            json!({"type":"result","subtype":"success","is_error":false,"run_budget_version":1,"session_id":"engine-session","num_turns":1,"turn_budget":{"max_turns":10,"source":"default","consumed":1},"continuation":{"session_id":"engine-session","resumable":false}})
        } else {
            json!({"type":"result","subtype":"success","is_error":false,"run_budget_version":1,"session_id":"engine-session","num_turns":1,"turn_budget":{"max_turns":12,"source":"explicit","consumed":1},"continuation":{"session_id":"engine-session","resumable":false}})
        };
        let mut second = f.command();
        second.env("TEST_BUDGET_RESULT", receipt.to_string()).args([
            "run",
            "coven-code",
            "--continue",
            older,
        ]);
        if !ordinary {
            second.args(["--max-turns", "12", "--stream-json"]);
        }
        let output = second.args(["--", "second"]).output_serialized().unwrap();
        assert!(output.status.success(), "{output:?}");
        fs::remove_file(f.0.path().join("argv.json")).unwrap();
        let third = f
            .command()
            .args([
                "run",
                "coven-code",
                "--continue",
                older,
                "--max-turns",
                "12",
                "--stream-json",
                "--",
                "third",
            ])
            .output_serialized()
            .unwrap();
        assert!(
            !third.status.success(),
            "A failed newer save must invalidate the whole engine conversation: {third:?}"
        );
        assert!(
            !f.0.path().join("argv.json").exists(),
            "Unconfirmed history must fail before work starts"
        );
    }
}

#[test]
fn a_parsed_one_shot_receipt_survives_stdout_disconnect() {
    use std::io::{BufRead, BufReader};
    use std::time::{Duration, Instant};
    let f = Fixture::new();
    let mut child = f
        .command()
        .env("TEST_RESULT_GATE", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "hello",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    let pipe = child.stdout.take().unwrap();
    log_owned_pipe("stdout-read", &pipe);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(pipe).lines();
        let forwarded = lines.any(|line| {
            line.ok()
                .and_then(|line| serde_json::from_str::<Value>(&line).ok())
                .is_some_and(|value| value["type"] == "text_delta")
        });
        drop(lines); // Close the consumer only after initial output was forwarded.
        let _ = tx.send(forwarded);
    });
    let ready = rx.recv_timeout(Duration::from_secs(30));
    fs::write(f.0.path().join("release"), "").unwrap();
    // Hang guard, not a promptness assertion. The fixture gate also has its
    // own deadline, so an error cannot leave a permanently waiting engine.
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!(
                "consumer did not settle after disconnect: {:?}",
                child.wait_with_output()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let out = child.wait_with_output().unwrap();
    assert!(ready.unwrap(), "{out:?}");
    assert!(!out.status.success());
    let listing = f
        .command()
        .args(["sessions", "--json"])
        .output_serialized()
        .unwrap();
    let sessions: Value = serde_json::from_slice(&listing.stdout).unwrap();
    assert_eq!(
        sessions["sessions"][0]["conversation_id"], "engine-session",
        "{out:?}"
    );
}

#[test]
fn budget_probe_is_bound_to_the_executable_that_launches_work() {
    let f = Fixture::new();
    let root = f.0.path().join("home/.coven/engine");
    for version in ["verified", "unverified"] {
        let dir = root.join(version);
        fs::create_dir_all(&dir).unwrap();
        let probe = if version == "verified" {
            r#"printf 'unverified' > "$HOME/.coven/engine/current""#
        } else {
            "printf '{}\\n'; exit 0"
        };
        let script = format!(
            r#"#!/bin/sh
if [ "$#" -eq 1 ] && [ "$1" = --run-budget-capabilities ]; then
    {probe}
elif [ "$#" -ne 1 ] || [ "$1" != --version ]; then
    printf '%s' '{version}' > selected-engine
fi
exec ./engine "$@"
"#
        );
        let file = dir.join("coven-code");
        fs::write(&file, script).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(root.join("current"), "verified").unwrap();
    let out = f
        .command()
        .env_remove("COVEN_ENGINE_BIN")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "hello",
        ])
        .output_serialized()
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("current")).unwrap(),
        "unverified",
        "{out:?}"
    );
    let selected = fs::read_to_string(f.0.path().join("selected-engine")).ok();
    if out.status.success() {
        assert_eq!(
            selected.as_deref(),
            Some("verified"),
            "A changed managed selector must not launch an unprobed engine: {out:?}"
        );
    } else {
        assert!(
            selected.is_none(),
            "An unsupported replacement must fail before work: {out:?}"
        );
    }
}

#[test]
fn a_history_stopped_before_any_receipt_starts_again_under_its_own_id() {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let f = Fixture::new();
        // The first message is stopped, then so is the first retry.
        let ledger = end_a_run_without_a_receipt(&f, &["--", "first"], signal);
        fs::remove_file(f.0.path().join("release")).unwrap();
        end_a_run_without_a_receipt(&f, &["--continue", &ledger, "--", "retry"], signal);
        fs::remove_file(f.0.path().join("release")).unwrap();
        for (attempt, flag) in [(1, "--session-id"), (2, "--resume")] {
            let next = f
                .command()
                .env("TEST_ECHO_SESSION", "1")
                .args(["run", "coven-code", "--continue", &ledger])
                .args([
                    "--max-turns",
                    "12",
                    "--stream-json",
                    "--",
                    "after the stops",
                ])
                .output_serialized()
                .unwrap();
            assert!(
                next.status.success(),
                "signal {signal}, attempt {attempt}: {next:?}"
            );
            let args = f.args();
            let at = args
                .iter()
                .position(|arg| arg == flag)
                .unwrap_or_else(|| panic!("signal {signal}, attempt {attempt}: {args:?}"));
            assert_eq!(args[at + 1], ledger, "signal {signal}, attempt {attempt}");
            let receipt = frames(&next).pop().unwrap();
            assert_eq!(receipt["continuation"]["resumable"], true, "{receipt}");
        }
    }
}

/// #1854: a history created before run-budget v1 has no continuation row. A
/// budgeted resume of it cannot be replaying unfinished budgeted work, so it
/// starts observing the history instead of refusing.
#[test]
fn a_budgeted_resume_starts_observing_a_history_created_before_run_budget_v1() {
    let f = Fixture::new();
    // The legacy run: no budget, and an engine that neither offers v1 nor
    // returns a v1 receipt, so nothing records this history as observed. The
    // engine keeps the id it was asked to use, which is the ledger id.
    let legacy = f
        .command()
        .env("TEST_BUDGET_CAPS", "{}")
        .env("TEST_ECHO_SESSION", "1")
        .env("TEST_LEGACY_RESULT", "1")
        .args(["run", "coven-code", "--stream-json", "--", "hello"])
        .output_serialized()
        .unwrap();
    assert!(legacy.status.success(), "{legacy:?}");
    let ledger = frames(&legacy)
        .iter()
        .find_map(|frame| frame["session_id"].as_str().map(str::to_owned))
        .expect("legacy run reported its ledger id");

    let resume = |prompt: &str| {
        f.command()
            .env("TEST_ECHO_SESSION", "1")
            .args([
                "run",
                "coven-code",
                "--max-turns",
                "12",
                "--stream-json",
                "--continue",
                &ledger,
                "--",
                prompt,
            ])
            .output_serialized()
            .unwrap()
    };
    let resumed = resume("continue");
    assert!(resumed.status.success(), "{resumed:?}");
    let args = f.args();
    let at = args.iter().position(|x| x == "--resume").unwrap();
    assert_eq!(args[at + 1], ledger);
    assert_eq!(
        args[args.iter().position(|x| x == "--max-turns").unwrap() + 1],
        "12"
    );
    // The history is observed from here on: its confirmed save continues.
    let again = resume("continue again");
    assert!(again.status.success(), "{again:?}");
    let args = f.args();
    let at = args.iter().position(|x| x == "--resume").unwrap();
    assert_eq!(args[at + 1], ledger);
}

/// #1854: the engine already holds a save of a history v1 first met on a
/// budgeted resume. If that resume is stopped before any receipt, the next
/// one must still resume the save, not start the conversation again under
/// the same id as it would for a fresh history that never saved.
#[test]
fn a_stopped_first_budgeted_resume_of_an_unobserved_history_still_resumes_it() {
    for signal in [libc::SIGTERM, libc::SIGKILL] {
        let f = Fixture::new();
        let legacy = f
            .command()
            .env("TEST_BUDGET_CAPS", "{}")
            .env("TEST_ECHO_SESSION", "1")
            .env("TEST_LEGACY_RESULT", "1")
            .args(["run", "coven-code", "--stream-json", "--", "hello"])
            .output_serialized()
            .unwrap();
        assert!(legacy.status.success(), "signal {signal}: {legacy:?}");
        let ledger = frames(&legacy)
            .iter()
            .find_map(|frame| frame["session_id"].as_str().map(str::to_owned))
            .expect("legacy run reported its ledger id");

        end_a_run_without_a_receipt(&f, &["--continue", &ledger, "--", "stopped"], signal);
        fs::remove_file(f.0.path().join("release")).unwrap();

        let next = f
            .command()
            .env("TEST_ECHO_SESSION", "1")
            .args(["run", "coven-code", "--continue", &ledger])
            .args(["--max-turns", "12", "--stream-json", "--", "after the stop"])
            .output_serialized()
            .unwrap();
        assert!(next.status.success(), "signal {signal}: {next:?}");
        let args = f.args();
        let at = args
            .iter()
            .position(|arg| arg == "--resume")
            .unwrap_or_else(|| panic!("signal {signal}: the save was not resumed: {args:?}"));
        assert_eq!(args[at + 1], ledger, "signal {signal}");
        assert!(
            !args.iter().any(|arg| arg == "--session-id"),
            "signal {signal}: the conversation was started again: {args:?}"
        );
    }
}

/// The engine-history lock and the ledger owner have different lifetimes.
/// A daemon restart must distinguish two direct runs even if neither has
/// ever had a registration in the daemon's runtime.
#[test]
fn startup_reconciles_a_killed_direct_owner_but_preserves_a_live_one() {
    use std::time::{Duration, Instant};

    let f = Fixture::new();
    let dead_id = end_a_run_without_a_receipt(&f, &["--", "first"], libc::SIGKILL);
    // Use a separate fixture for the second engine's barriers, sharing only
    // the ledger. The first engine can finish reading its own release file.
    let live = Fixture::new();
    let mut child = live
        .command()
        .env("COVEN_HOME", f.0.path().join("state"))
        .env("TEST_RESULT_GATE", "1")
        .env("TEST_ECHO_SESSION", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "second",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn_serialized()
        .unwrap();
    // The file barrier orders startup. This timeout only bounds a wedge.
    let started = Instant::now();
    let deadline = started + Duration::from_secs(60);
    while !live.0.path().join("ready").exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
            let _ = child.kill();
            panic!(
                "second engine failed to start after {:?}: {:?}",
                started.elapsed(),
                child.wait_with_output()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let start = f.command().args(["daemon", "start"]).output_serialized();
    let during = f
        .command()
        .args(["sessions", "--all", "--json"])
        .output_serialized();
    let stop = f.command().args(["daemon", "stop"]).output_serialized();
    fs::write(live.0.path().join("release"), "").unwrap();
    let result = child.wait_with_output().unwrap();
    for output in [start.unwrap(), stop.unwrap(), result] {
        assert!(output.status.success(), "{output:?}");
    }
    let during = during.unwrap();
    assert!(during.status.success(), "{during:?}");
    let listing: Value = serde_json::from_slice(&during.stdout).unwrap();
    let rows = listing["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r["id"] == dead_id));
    for row in rows {
        let expected = if row["id"] == dead_id {
            "orphaned"
        } else {
            "running"
        };
        assert_eq!(row["status"], expected, "{row:?}");
    }
}

#[test]
fn capability_cache_skips_repeat_probes_invalidates_on_swap_and_honors_opt_outs() {
    let f = Fixture::new();
    let probe_marker = f.0.path().join("capability-checked");
    let cache_file =
        f.0.path()
            .join("state")
            .join("cache")
            .join("engine-capabilities-v1.json");

    // 1. Cold budgeted run probes `--run-budget-capabilities` and writes cache.
    let first = f
        .command()
        .env("TEST_ECHO_SESSION", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "first turn",
        ])
        .output_serialized()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    assert!(probe_marker.exists(), "cold run must probe capabilities");
    assert!(
        cache_file.exists(),
        "cold run must persist stat-validated cache file"
    );

    // 2. Warm budgeted run reuses the cache with zero capability probe spawns.
    fs::remove_file(&probe_marker).unwrap();
    let second = f
        .command()
        .env("TEST_ECHO_SESSION", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "second turn",
        ])
        .output_serialized()
        .unwrap();
    assert!(second.status.success(), "{second:?}");
    assert!(
        !probe_marker.exists(),
        "warm budgeted run must skip --run-budget-capabilities probe"
    );

    // 3. `--no-cache` forces a live capability probe.
    let no_cache_flag = f
        .command()
        .env("TEST_ECHO_SESSION", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--no-cache",
            "--stream-json",
            "--",
            "no cache flag",
        ])
        .output_serialized()
        .unwrap();
    assert!(no_cache_flag.status.success(), "{no_cache_flag:?}");
    assert!(
        probe_marker.exists(),
        "--no-cache must bypass the capability cache"
    );

    // 4. `COVEN_NO_CAPABILITY_CACHE=1` forces a live capability probe.
    fs::remove_file(&probe_marker).unwrap();
    let no_cache_env = f
        .command()
        .env("TEST_ECHO_SESSION", "1")
        .env("COVEN_NO_CAPABILITY_CACHE", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "no cache env",
        ])
        .output_serialized()
        .unwrap();
    assert!(no_cache_env.status.success(), "{no_cache_env:?}");
    assert!(
        probe_marker.exists(),
        "COVEN_NO_CAPABILITY_CACHE=1 must bypass the capability cache"
    );

    // 5. Replacing the engine binary invalidates the cache and probes again.
    fs::remove_file(&probe_marker).unwrap();
    let engine_path = f.0.path().join("engine");
    let swapped = f.0.path().join("engine-swapped");
    let mut script = fs::read_to_string(&engine_path).unwrap();
    script.push_str("\n# replaced engine binary\n");
    fs::write(&swapped, script).unwrap();
    fs::set_permissions(&swapped, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&swapped, &engine_path).unwrap();

    let after_swap = f
        .command()
        .env("TEST_ECHO_SESSION", "1")
        .args([
            "run",
            "coven-code",
            "--max-turns",
            "12",
            "--stream-json",
            "--",
            "after engine replacement",
        ])
        .output_serialized()
        .unwrap();
    assert!(after_swap.status.success(), "{after_swap:?}");
    assert!(
        probe_marker.exists(),
        "replacing the engine binary must invalidate the stat cache"
    );
}
