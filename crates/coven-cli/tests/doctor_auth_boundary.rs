use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;
use sysinfo::{Pid, ProcessesToUpdate, System};

#[derive(Debug)]
struct Invocation {
    executable: String,
    pid: u32,
    args: Vec<String>,
}

struct ProbeFixture {
    _temp_dir: tempfile::TempDir,
    root: PathBuf,
    bin_dir: PathBuf,
    engine: PathBuf,
}

impl ProbeFixture {
    fn new() -> Result<Self> {
        let temp_dir = tempfile::tempdir()?;
        let root = temp_dir.path().to_path_buf();
        let bin_dir = root.join("bin");
        fs::create_dir_all(&bin_dir)?;

        let compiled = root.join(platform_executable_name("doctor-auth-probe"));
        let source =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/doctor_auth_probe.rs");
        let rustc = std::env::var_os("RUSTC")
            .unwrap_or_else(|| OsString::from(if cfg!(windows) { "rustc.exe" } else { "rustc" }));
        let compile = Command::new(rustc)
            .arg("--edition=2021")
            .arg("-o")
            .arg(&compiled)
            .arg(&source)
            .output()
            .context("failed to compile Doctor auth probe")?;
        anyhow::ensure!(
            compile.status.success(),
            "Doctor auth probe failed to compile:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        );

        let engine = install_probe_as(&compiled, &bin_dir, "coven-code")?;
        for harness in ["codex", "claude", "copilot"] {
            install_probe_as(&compiled, &bin_dir, harness)?;
        }

        Ok(Self {
            _temp_dir: temp_dir,
            root,
            bin_dir,
            engine,
        })
    }

    fn run(&self, label: &str, mode: &str, json: bool) -> Result<ProbeRun> {
        let args: &[&str] = if json {
            &["doctor", "--json"]
        } else {
            &["doctor"]
        };
        self.run_command(label, mode, args)
    }

    fn run_command(&self, label: &str, mode: &str, args: &[&str]) -> Result<ProbeRun> {
        let home = self.root.join(format!("home-{label}"));
        let config = self.root.join(format!("config-{label}"));
        // A busy macOS host can block creation of the first invocation log
        // longer than the whole engine budget (#2027). Bind before timing.
        #[cfg(unix)]
        let recorder = ProbeRecorder::new()?;
        #[cfg(unix)]
        let log = recorder.path();
        #[cfg(not(unix))]
        let log = self.root.join(format!("invocations-{label}.log"));
        let descendant_pid_file = self.root.join(format!("descendant-{label}.pid"));
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&config)?;

        let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
        command
            .args(args)
            .env("COVEN_HOME", &home)
            .env("COVEN_ENGINE_BIN", &self.engine)
            .env("COVEN_DOCTOR_PROBE_LOG", &log)
            .env("COVEN_DOCTOR_PROBE_MODE", mode)
            .env("COVEN_DOCTOR_DESCENDANT_PID_FILE", &descendant_pid_file)
            .env("PATH", path_containing_only(&self.bin_dir)?)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env_remove("COVEN_HARNESS_ADAPTER_MANIFEST")
            .env_remove("COVEN_HARNESS_ADAPTER_DIRS");
        if cfg!(windows) {
            command.env("PATHEXT", ".EXE");
        }
        let started = Instant::now();
        let output = command
            .output()
            .with_context(|| format!("{label} could not run CLI after {:?}", started.elapsed()))?;
        let elapsed = started.elapsed();
        let status = output.status;
        anyhow::ensure!(status.success(), "{label} CLI {status} after {elapsed:?}");
        #[cfg(unix)]
        let records = recorder.read();
        #[cfg(not(unix))]
        let records = read_invocations(&log);
        let invocations = records.with_context(|| {
            format!("{label} CLI {status} after {elapsed:?}, invalid probe evidence")
        })?;
        let descendant_pid = fs::read_to_string(&descendant_pid_file)
            .ok()
            .and_then(|value| value.trim().parse().ok());
        eprintln!(
            "probe summary {label} CLI {status} after {elapsed:?}, invocations={}, descendant={}",
            invocations.len(),
            descendant_pid.is_some()
        );
        Ok(ProbeRun {
            output,
            elapsed,
            invocations,
            descendant_pid,
        })
    }
}

struct ProbeRun {
    output: Output,
    elapsed: Duration,
    invocations: Vec<Invocation>,
    descendant_pid: Option<u32>,
}

#[test]
fn doctor_auth_boundary_is_offline_hermetic_and_failure_bounded() -> Result<()> {
    let fixture = ProbeFixture::new()?;

    let configured = fixture.run("configured", "configured", true)?;
    let configured_json = parse_json("configured auth", &configured.output)?;
    assert_eq!(credential_status(&configured_json, "engine"), "warn");
    assert_eq!(
        credential_message(&configured_json, "engine"),
        "authentication configured; provider turn not verified"
    );
    for harness in ["codex", "claude", "copilot"] {
        assert_eq!(harness_status(&configured_json, harness), "pass");
        assert_eq!(credential_status(&configured_json, harness), "warn");
    }
    for (harness, setup_command) in [
        ("codex", "coven setup codex"),
        ("claude", "coven setup claude"),
        ("copilot", "coven setup copilot"),
    ] {
        assert_eq!(
            credential_hint(&configured_json, harness),
            format!(
                "authenticate or inspect local setup with: {setup_command}; verify provider access with an explicitly authorized test turn"
            )
        );
    }
    assert_only_local_engine_probes(&configured.invocations);

    let unconfigured = fixture.run("unconfigured", "unconfigured", false)?;
    let prose = String::from_utf8_lossy(&unconfigured.output.stdout);
    assert!(
        prose.contains("[--] Coven Code (engine) — authentication not configured"),
        "unconfigured engine auth must be advisory"
    );
    assert!(
        !prose.contains("[!!] Coven Code (engine)"),
        "unconfigured engine auth must not look blocking"
    );
    assert!(
        prose.contains("verify provider access with an explicitly authorized test turn"),
        "setup commands must not be presented as provider verification"
    );
    assert_only_local_engine_probes(&unconfigured.invocations);

    let exit_two = fixture.run("exit-two", "exit2", true)?;
    let exit_two_json = parse_json("non-contract auth exit", &exit_two.output)?;
    assert_eq!(credential_status(&exit_two_json, "engine"), "warn");
    assert_eq!(
        credential_message(&exit_two_json, "engine"),
        "authentication status unavailable; provider turn not verified"
    );
    assert_only_local_engine_probes(&exit_two.invocations);

    let timed_out = fixture.run("timeout", "timeout", true)?;
    anyhow::ensure!(
        timed_out.elapsed < Duration::from_secs(12),
        "Doctor did not enforce its shared engine-probe deadline: {:?}",
        timed_out.elapsed
    );
    let timeout_json = parse_json("timed-out auth probe", &timed_out.output)?;
    assert_eq!(credential_status(&timeout_json, "engine"), "warn");
    assert_eq!(
        credential_message(&timeout_json, "engine"),
        "authentication status unavailable; provider turn not verified"
    );
    assert_only_local_engine_probes(&timed_out.invocations);
    let timeout_pid = timed_out
        .invocations
        .iter()
        .find(|invocation| invocation.args == ["auth", "status", "--json"])
        .expect("timed-out auth invocation")
        .pid;
    assert_process_stopped(timeout_pid, "timed-out auth probe");

    let assert_descendant = |label: &str| -> Result<()> {
        let descendant = fixture.run(label, "descendant", true)?;
        anyhow::ensure!(
            descendant.elapsed < Duration::from_secs(12),
            "a descendant-held stdout pipe escaped Doctor's bound: {:?}",
            descendant.elapsed
        );
        let descendant_json = parse_json("stdout-holding descendant", &descendant.output)?;
        assert_eq!(credential_status(&descendant_json, "engine"), "warn");
        assert_eq!(
            credential_message(&descendant_json, "engine"),
            "authentication configured; provider turn not verified"
        );
        assert_only_local_engine_probes(&descendant.invocations);
        let descendant_parent_pid = descendant
            .invocations
            .iter()
            .find(|invocation| invocation.args == ["auth", "status", "--json"])
            .expect("descendant-mode auth invocation")
            .pid;
        let descendant_pid = descendant
            .descendant_pid
            .context("probe did not record stdout-holding descendant pid")?;
        assert_process_stopped(descendant_parent_pid, "descendant-mode engine parent");
        assert_process_stopped(descendant_pid, "stdout-holding engine descendant");
        Ok(())
    };
    assert_descendant("descendant")?;
    #[cfg(windows)]
    for attempt in 0..3 {
        assert_descendant(&format!("descendant-stress-{attempt}"))?;
    }

    Ok(())
}

fn platform_executable_name(stem: &str) -> String {
    if cfg!(windows) {
        format!("{stem}.exe")
    } else {
        stem.to_string()
    }
}

// This is Cave's documented execution contract, not a tight assertion around
// normal process scheduling. The broken version probe waits twenty seconds.
fn assert_doctor_deadline(run: &ProbeRun) {
    assert!(
        run.elapsed < Duration::from_secs(6),
        "Doctor exceeded Cave's six-second execution deadline: {:?}",
        run.elapsed
    );
}

fn assert_probe_cleanup(run: &ProbeRun) {
    for invocation in &run.invocations {
        assert_eq!(invocation.executable, "coven-code");
        assert!(
            invocation.args == ["--version"] || invocation.args == ["auth", "status", "--json"],
            "unexpected engine command: {invocation:?}"
        );
        assert_process_stopped(invocation.pid, "engine probe");
    }
    if let Some(pid) = run.descendant_pid {
        assert_process_stopped(pid, "version stdout holder");
    }
}

#[test]
fn doctor_version_probe_is_bounded_and_cleans_up() -> Result<()> {
    let fixture = ProbeFixture::new()?;
    let run = fixture.run("version-timeout", "version-timeout", true)?;
    assert_probe_cleanup(&run);
    assert_doctor_deadline(&run);
    let document = parse_json("version timeout", &run.output)?;
    assert_eq!(check(&document, "engine")["status"], "warn");
    assert_eq!(
        credential_message(&document, "engine"),
        "authentication status unavailable; provider turn not verified"
    );
    assert_eq!(run.invocations.len(), 1, "no new probe after the deadline");
    assert_eq!(run.invocations[0].args, ["--version"]);
    Ok(())
}

#[test]
fn cli_version_remains_available_when_the_engine_probe_hangs() -> Result<()> {
    let fixture = ProbeFixture::new()?;
    let run = fixture.run_command("cli-version", "version-timeout", &["--version"])?;
    assert_probe_cleanup(&run);
    assert_doctor_deadline(&run);
    let version = String::from_utf8_lossy(&run.output.stdout);
    assert!(version.starts_with("coven "));
    assert!(version.contains("engine coven-code unknown"));
    assert!(!version.contains("engine not installed"));
    assert_eq!(run.invocations.len(), 1);
    assert_eq!(run.invocations[0].args, ["--version"]);
    Ok(())
}

#[test]
fn doctor_version_descendants_do_not_hold_output_open() -> Result<()> {
    let fixture = ProbeFixture::new()?;
    let run = fixture.run("version-descendant", "version-descendant", true)?;
    assert!(
        run.descendant_pid.is_some(),
        "fixture must spawn a descendant"
    );
    assert_probe_cleanup(&run);
    assert_doctor_deadline(&run);
    let document = parse_json("version stdout holder", &run.output)?;
    assert_eq!(check(&document, "engine")["status"], "pass");
    assert_only_local_engine_probes(&run.invocations);
    Ok(())
}

#[test]
fn doctor_combined_engine_faults_share_one_deadline() -> Result<()> {
    let fixture = ProbeFixture::new()?;
    let run = fixture.run("combined-timeout", "combined-timeout", true)?;
    assert_probe_cleanup(&run);
    assert_doctor_deadline(&run);
    let document = parse_json("combined slow engine probes", &run.output)?;
    match check(&document, "engine")["status"].as_str() {
        // The version may answer just as the shared budget runs out. Doctor
        // then reports authentication unavailable, and the auth probe either
        // never starts or is stopped before it records its invocation.
        Some("pass") if run.invocations.len() == 1 => {
            assert_eq!(run.invocations[0].args, ["--version"]);
        }
        Some("pass") => assert_only_local_engine_probes(&run.invocations),
        Some("warn") => {
            // Cold engine loading plus the two-second response delay may use
            // the whole budget. Report unknown and do not start another probe.
            assert_eq!(run.invocations.len(), 1);
            assert_eq!(run.invocations[0].args, ["--version"]);
        }
        other => panic!("unexpected version classification: {other:?}"),
    }
    assert_eq!(
        credential_message(&document, "engine"),
        "authentication status unavailable; provider turn not verified"
    );
    Ok(())
}

#[test]
fn doctor_version_failures_remain_private_and_unavailable() -> Result<()> {
    let fixture = ProbeFixture::new()?;
    for mode in ["version-flood", "version-malformed", "version-nonzero"] {
        let run = fixture.run(mode, mode, true)?;
        assert_probe_cleanup(&run);
        let document = parse_json(mode, &run.output)?;
        let engine = check(&document, "engine");
        assert_eq!(
            engine["status"], "warn",
            "{mode} cannot establish a version"
        );
        assert!(engine["hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("coven engine install")));
        assert!(!String::from_utf8_lossy(&run.output.stdout).contains("private-version-sentinel"));
        assert!(!String::from_utf8_lossy(&run.output.stderr).contains("private-version-sentinel"));
        assert_only_local_engine_probes(&run.invocations);
    }
    Ok(())
}

fn install_probe_as(compiled: &Path, bin_dir: &Path, name: &str) -> Result<PathBuf> {
    let destination = bin_dir.join(platform_executable_name(name));
    fs::copy(compiled, &destination)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o755))?;
    }
    Ok(destination)
}

fn path_containing_only(bin_dir: &Path) -> Result<OsString> {
    std::env::join_paths([bin_dir]).context("construct isolated probe PATH")
}

// Each datagram holds one complete invocation. No network interface, helper
// thread or inherited descriptor is needed. The CLI has exited before we drain.
#[cfg(unix)]
struct ProbeRecorder {
    socket: std::os::unix::net::UnixDatagram,
    directory: tempfile::TempDir,
}

#[cfg(unix)]
impl ProbeRecorder {
    fn new() -> Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        // The host's TMPDIR plus a test name can exceed sockaddr_un.sun_path.
        let directory = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let socket = std::os::unix::net::UnixDatagram::bind(directory.path().join("events"))?;
        socket.set_nonblocking(true)?;
        Ok(Self { socket, directory })
    }

    fn path(&self) -> PathBuf {
        self.directory.path().join("events")
    }

    fn read(&self) -> Result<Vec<Invocation>> {
        let mut text = String::new();
        let mut bytes = [0; 512];
        loop {
            match self.socket.recv(&mut bytes) {
                Ok(n) => {
                    anyhow::ensure!(n < bytes.len(), "oversized probe receipt");
                    let line = std::str::from_utf8(&bytes[..n])?;
                    anyhow::ensure!(
                        line.ends_with('\n') && line.lines().count() == 1,
                        "incomplete probe receipt"
                    );
                    text.push_str(line);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err.into()),
            }
        }
        parse_invocations(&text)
    }
}

fn read_invocations(path: &Path) -> Result<Vec<Invocation>> {
    parse_invocations(&fs::read_to_string(path).context("read invocation log")?)
}

fn parse_invocations(text: &str) -> Result<Vec<Invocation>> {
    anyhow::ensure!(!text.is_empty(), "no probe invocation recorded");
    anyhow::ensure!(text.ends_with('\n'), "truncated probe receipt");
    let mut records = Vec::new();
    for line in text.lines() {
        let mut fields = line.splitn(3, '\t');
        let executable = fields.next().context("missing probe executable")?;
        anyhow::ensure!(executable == "coven-code", "unexpected probe executable");
        let pid = fields.next().context("missing probe pid")?.parse::<u32>()?;
        anyhow::ensure!(pid != 0, "invalid probe pid");
        let args = fields.next().context("missing probe arguments")?;
        let expected = match records.len() {
            0 => "--version",
            1 => "auth\u{1f}status\u{1f}--json",
            _ => anyhow::bail!("unexpected additional probe"),
        };
        anyhow::ensure!(
            args == expected,
            "missing or unexpected probe at position {}",
            records.len() + 1
        );
        records.push(Invocation {
            executable: executable.to_owned(),
            pid,
            args: args.split('\u{1f}').map(str::to_owned).collect(),
        });
    }
    Ok(records)
}

fn assert_only_local_engine_probes(invocations: &[Invocation]) {
    assert_eq!(
        invocations.len(),
        2,
        "Doctor must run exactly the two local engine probes: {invocations:#?}"
    );
    assert!(
        invocations
            .iter()
            .all(|invocation| invocation.executable == "coven-code"),
        "Doctor must not launch a provider harness: {invocations:#?}"
    );
    assert!(
        invocations
            .iter()
            .any(|invocation| invocation.args == ["--version"]),
        "missing engine version probe: {invocations:#?}"
    );
    assert!(
        invocations
            .iter()
            .any(|invocation| invocation.args == ["auth", "status", "--json"]),
        "missing local engine auth probe: {invocations:#?}"
    );
}

fn parse_json(label: &str, output: &Output) -> Result<Value> {
    serde_json::from_slice(&output.stdout)
        .with_context(|| format!("{label} did not emit one JSON document"))
}

fn check<'a>(document: &'a Value, id: &str) -> &'a Value {
    document["checks"]
        .as_array()
        .expect("Doctor checks array")
        .iter()
        .find(|check| check["id"] == id)
        .unwrap_or_else(|| panic!("missing Doctor check {id}"))
}

fn harness_status<'a>(document: &'a Value, harness: &str) -> &'a str {
    check(document, &format!("harness:{harness}"))["status"]
        .as_str()
        .expect("harness status string")
}

fn credential_status<'a>(document: &'a Value, harness: &str) -> &'a str {
    check(document, &format!("credentials:{harness}"))["status"]
        .as_str()
        .expect("credential status string")
}

fn credential_message<'a>(document: &'a Value, harness: &str) -> &'a str {
    check(document, &format!("credentials:{harness}"))["message"]
        .as_str()
        .expect("credential message string")
}

fn credential_hint<'a>(document: &'a Value, harness: &str) -> &'a str {
    check(document, &format!("credentials:{harness}"))["hint"]
        .as_str()
        .expect("credential hint string")
}

fn process_is_running(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    let mut system = System::new().expect("initialize process inspection");
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some()
}

fn assert_process_stopped(pid: u32, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while process_is_running(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !process_is_running(pid),
        "Doctor returned without stopping {label} pid {pid}"
    );
}

#[test]
fn probe_log_rejects_missing_empty_truncated_and_lost_first_invocations() -> Result<()> {
    let root = tempfile::tempdir()?;
    let log = root.path().join("probe.log");
    assert!(read_invocations(&log).is_err(), "missing log");
    let version = "coven-code\t23\t--version\n";
    let auth = "coven-code\t29\tauth\u{1f}status\u{1f}--json\n";
    for invalid in [
        "",
        "coven-code\t",
        "coven-code\t23\t--version",
        "coven-code\t0\t--version\n",
        "coven-code\t23\t--vers\n",
        "coven-code\t23\t--version\u{1f}\n",
        "codex\t23\t--version\n",
        auth,
    ] {
        fs::write(&log, invalid)?;
        assert!(read_invocations(&log).is_err(), "invalid probe evidence");
    }
    fs::write(&log, format!("{version}coven-code\t29\tauth"))?;
    assert!(read_invocations(&log).is_err(), "truncated second probe");
    fs::write(&log, format!("{version}{auth}"))?;
    assert_only_local_engine_probes(&read_invocations(&log)?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn recorder_requires_one_complete_invocation_per_datagram() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixDatagram;

    let recorder = ProbeRecorder::new()?;
    assert_eq!(
        fs::metadata(recorder.directory.path())?
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert!(recorder.read().is_err(), "no engine started");
    let sender = UnixDatagram::unbound()?;
    for invalid in [
        b"coven-code\t23\t--version".as_slice(),
        b"coven-code\t23\t--version\ncoven-code\t29\tauth\x1fstatus\x1f--json\n",
        &[b'x'; 513],
    ] {
        sender.send_to(invalid, recorder.path())?;
        assert!(recorder.read().is_err(), "invalid datagram");
    }
    sender.send_to(b"coven-code\t23\t--version\n", recorder.path())?;
    sender.send_to(
        b"coven-code\t29\tauth\x1fstatus\x1f--json\n",
        recorder.path(),
    )?;
    assert_only_local_engine_probes(&recorder.read()?);
    Ok(())
}
