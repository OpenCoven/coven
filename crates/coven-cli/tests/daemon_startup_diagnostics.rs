#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

#[path = "fixtures/daemon_startup_diagnostics.rs"]
mod daemon_startup_diagnostics;

#[path = "fixtures/sqlite_store_fixtures.rs"]
mod sqlite_store_fixtures;

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

const RUNTIME_PHASES: &[&str] = &[
    "runtime-initialize-begin",
    "orphaned-sessions-end",
    "stale-created-sessions-end",
    "afs-recovery-end",
    "session-runtime-end",
    "threads-scheduler-end",
    "maintenance-scheduler-end",
    "liveness-sweeper-end",
    "automations-scheduler-end",
    "mobile-gateway-end",
    "api-accept-loop-enter",
];

struct OwnedChild(Child);

struct StartupFailureReport<'a> {
    home: &'a Path,
    started: Instant,
    complete: bool,
}

impl Drop for StartupFailureReport<'_> {
    fn drop(&mut self) {
        if !self.complete {
            // Constructed before owned children and after TempDir: cleanup
            // runs first, then filtered capture, then fixture removal. This
            // also runs on Result propagation and assertion unwinding.
            let _ = writeln!(
                std::io::stderr(),
                "startup exercise failed elapsed_ms={}\n{}",
                self.started.elapsed().as_millis(),
                daemon_startup_diagnostics::capture_startup_checkpoints(self.home)
            );
        }
    }
}

impl OwnedChild {
    fn terminate(&mut self) -> Result<()> {
        if self.0.try_wait()?.is_none() {
            self.0.kill().context("terminate own foreground daemon")?;
        }
        self.0.wait().context("reap own foreground daemon")?;
        Ok(())
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_coven"));
    command.env_clear();
    for name in ["PATH", "Path", "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .args(args)
        .current_dir(root)
        .env("HOME", root.join("user"))
        .env("USERPROFILE", root.join("user"))
        .env("COVEN_HOME", root.join("coven"))
        .env("XDG_CONFIG_HOME", root.join("user/config"))
        .env("XDG_DATA_HOME", root.join("user/data"))
        .env("XDG_CACHE_HOME", root.join("user/cache"))
        .env("TMPDIR", root.join("tmp"))
        .env("TMP", root.join("tmp"))
        .env("TEMP", root.join("tmp"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn wait_exit(child: &mut OwnedChild, deadline: Instant) -> Result<ExitStatus> {
    loop {
        if let Some(status) = child.0.try_wait()? {
            return Ok(status);
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "owned command exceeded test hang guard"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_bounded(path: &Path) -> Result<String> {
    let mut text = String::new();
    File::open(path)?
        .take(64 * 1024)
        .read_to_string(&mut text)?;
    Ok(text)
}

fn assert_runtime_phases(home: &Path, expected: &[&str]) -> Result<()> {
    let captured = daemon_startup_diagnostics::capture_startup_checkpoints(home);
    let mut phases = Vec::new();
    let mut previous_elapsed = 0;
    let mut previous_observer = 0;
    for line in captured.lines() {
        let Some(fields) = line.strip_prefix("startup_checkpoint phase=") else {
            continue;
        };
        let fields: Vec<_> = fields.split_whitespace().collect();
        if !RUNTIME_PHASES.contains(&fields[0]) {
            continue;
        }
        phases.push(fields[0]);
        let elapsed = fields[1]
            .strip_prefix("elapsed_ms=")
            .context("elapsed")?
            .parse::<u128>()?;
        let observer = fields[2]
            .strip_prefix("prior_observer_ms=")
            .context("observer")?
            .parse::<u128>()?;
        let interval = fields[3]
            .strip_prefix("interval_us=")
            .context("interval")?
            .parse::<u128>()?;
        assert!(
            elapsed >= previous_elapsed && observer >= previous_observer,
            "{captured}"
        );
        assert!(
            observer <= elapsed && interval <= elapsed * 1000 + 999,
            "{captured}"
        );
        previous_elapsed = elapsed;
        previous_observer = observer;
    }
    assert_eq!(phases, expected, "{captured}");
    Ok(())
}

/// The startup store closes on its own thread once the accept loop runs
/// (#1227), or on the way out of a startup that failed before readiness.
/// Either way both of its close checkpoints follow `preceding`.
fn assert_store_closes_after(home: &Path, preceding: &str, deadline: Instant) -> Result<()> {
    loop {
        let captured = daemon_startup_diagnostics::capture_startup_checkpoints(home);
        let phases: Vec<_> = captured
            .lines()
            .filter_map(|line| line.strip_prefix("startup_checkpoint phase="))
            .filter_map(|fields| fields.split_whitespace().next())
            .collect();
        let position = |phase: &str| phases.iter().position(|seen| *seen == phase);
        if let Some(end) = position("daemon-store-end") {
            let (Some(preceding), Some(begin)) =
                (position(preceding), position("store-close-begin"))
            else {
                anyhow::bail!("startup store close checkpoints incomplete:\n{captured}");
            };
            anyhow::ensure!(
                preceding < begin && begin < end,
                "startup store closed before its readiness boundary:\n{captured}"
            );
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "startup store close exceeded test hang guard:\n{captured}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn exercise_startup(fail_mobile: bool, unavailable_log: bool) -> Result<()> {
    exercise_startup_with(fail_mobile, unavailable_log, |_, _| Ok(()))
}

fn exercise_startup_with(
    fail_mobile: bool,
    unavailable_log: bool,
    after_launch: impl FnOnce(&Path, &mut OwnedChild) -> Result<()>,
) -> Result<()> {
    exercise_daemon(fail_mobile, unavailable_log, after_launch, |_, _| Ok(()))
}

fn exercise_daemon(
    fail_mobile: bool,
    unavailable_log: bool,
    after_launch: impl FnOnce(&Path, &mut OwnedChild) -> Result<()>,
    after_ready: impl FnOnce(&Path, &mut OwnedChild) -> Result<()>,
) -> Result<()> {
    // Short synthetic paths also fit the Unix socket pathname limit on macOS.
    let temp_base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let temp = tempfile::Builder::new()
        .prefix("coven-phases-")
        .tempdir_in(temp_base)?;
    let root = temp.path().canonicalize()?;
    let home = root.join("coven");
    let mut failure_report = StartupFailureReport {
        home: &home,
        started: Instant::now(),
        complete: false,
    };
    for directory in [&home, &root.join("user"), &root.join("tmp")] {
        fs::create_dir(directory)?;
    }
    if unavailable_log {
        fs::create_dir(home.join("daemon-recovery.log"))?;
    }
    if fail_mobile {
        let mobile = home.join("mobile");
        fs::create_dir(&mobile)?;
        let config = mobile.join("gateway.json");
        fs::write(
            &config,
            r#"{"enabled":true,"bind":"192.168.1.10:0","advertisedEndpoint":"https://192.168.1.10"}"#,
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&mobile, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
        }
    }
    let stderr_path = root.join("serve.stderr");
    let mut daemon = OwnedChild(
        command(&root, &["daemon", "serve"])
            .stderr(File::create(&stderr_path)?)
            .spawn_serialized()?,
    );
    after_launch(&home, &mut daemon)?;
    // A harness hang guard, not a startup-performance assertion or a change
    // to Coven's own lifecycle budget.
    let deadline = Instant::now() + Duration::from_secs(30);
    if fail_mobile {
        let status = wait_exit(&mut daemon, deadline)?;
        assert!(
            !status.success(),
            "invalid enabled mobile configuration was accepted"
        );
        assert!(read_bounded(&stderr_path)?.contains("mobile gateway bind port must be non-zero"));
        assert_runtime_phases(&home, &RUNTIME_PHASES[..9])?;
        assert_store_closes_after(&home, "automations-scheduler-end", deadline)?;
    } else {
        loop {
            anyhow::ensure!(
                daemon.0.try_wait()?.is_none(),
                "foreground daemon exited before readiness"
            );
            let output = root.join("status.json");
            let mut probe = OwnedChild(
                command(&root, &["daemon", "status", "--json"])
                    .stdout(File::create(&output)?)
                    .spawn_serialized()?,
            );
            let status = wait_exit(&mut probe, deadline)?;
            let result = read_bounded(&output)?;
            if status.success() {
                let status: serde_json::Value = serde_json::from_str(&result)?;
                if status["status"] == "running" {
                    assert_eq!(status["pid"].as_u64(), Some(u64::from(daemon.0.id())));
                    break;
                }
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "authenticated readiness exceeded test hang guard"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        if !unavailable_log {
            assert_runtime_phases(&home, RUNTIME_PHASES)?;
            assert_store_closes_after(&home, "api-accept-loop-enter", deadline)?;
        }
        after_ready(&home, &mut daemon)?;
    }
    daemon.terminate()?;
    assert!(
        daemon.0.try_wait()?.is_some(),
        "owned daemon cleanup not confirmed"
    );
    failure_report.complete = true;
    Ok(())
}

/// A real daemon start removes the launch folder a crash left behind, keeps one
/// it can't positively identify, and logs only counts (#1607). The temporary
/// folder is this test's own, through `TMPDIR`.
#[cfg(unix)]
#[test]
fn a_starting_daemon_removes_the_launch_folder_a_crash_left() -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .prefix("coven-reap-")
        .tempdir_in("/tmp")?;
    let root = temp.path().canonicalize()?;
    let home = root.join("coven");
    for directory in [&home, &root.join("user"), &root.join("tmp")] {
        fs::create_dir(directory)?;
    }
    let digest: String = Sha256::digest(home.as_os_str().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let prefix = format!("coven-launch-{}-", &digest[..16]);
    let crashed = root.join("tmp").join(format!("{prefix}crashed"));
    let unmarked = root.join("tmp").join(format!("{prefix}unmarked"));
    for folder in [&crashed, &unmarked] {
        fs::create_dir_all(folder.join("home"))?;
        fs::write(folder.join("home/transcript.jsonl"), "synthetic")?;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
    fs::write(
        crashed.join(".coven-launch"),
        format!("coven-scoped-launch/1\n{digest}\n"),
    )?;

    let _daemon = OwnedChild(command(&root, &["daemon", "serve"]).spawn_serialized()?);

    // A harness hang guard, not a startup-performance assertion.
    let deadline = Instant::now() + Duration::from_secs(30);
    let log_path = home.join("daemon-recovery.log");
    let log = loop {
        let log = read_bounded(&log_path).unwrap_or_default();
        if log.contains("scoped launch folders:") {
            break log;
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "the daemon logged no launch-folder sweep"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    assert!(
        log.contains(
            "scoped launch folders: removed=1 live=0 unattributed=1 incomplete=0 failed=0"
        ),
        "{log}"
    );
    assert!(!crashed.exists());
    assert!(unmarked.join("home/transcript.jsonl").exists());
    assert!(!log.contains(&prefix), "{log}");
    Ok(())
}

#[test]
fn native_startup_checkpoints_cover_initialization_through_authenticated_serving() -> Result<()> {
    exercise_startup(false, false)
}

#[test]
fn native_startup_checkpoints_omit_completion_after_mobile_initialization_failure() -> Result<()> {
    exercise_startup(true, false)
}

#[test]
fn native_startup_checkpoints_remain_advisory_when_log_is_unavailable() -> Result<()> {
    exercise_startup(false, true)
}

struct BackgroundCleanup<'a>(&'a Path);

impl Drop for BackgroundCleanup<'_> {
    fn drop(&mut self) {
        // The normal stop command authenticates the instance in this isolated
        // home; never signal a PID obtained from unauthenticated metadata.
        if let Ok(child) = command(self.0, &["daemon", "stop"]).spawn_serialized() {
            let _ = wait_exit(
                &mut OwnedChild(child),
                Instant::now() + Duration::from_secs(30),
            );
        }
    }
}

fn assert_background_guidance(home: &Path, message: &str) {
    for expected in [
        "mobile gateway configuration",
        "mobile/gateway.json",
        "non-zero",
        "coven daemon restart",
    ] {
        // Capture only on failure, before the stop command can change the log.
        // A record seen here may have arrived after the CLI stopped waiting.
        assert!(
            message.contains(expected),
            "missing {expected}: {message}\nbefore background cleanup:\n{}",
            daemon_startup_diagnostics::capture_startup_checkpoints(home)
        );
    }
    assert!(!message.contains("192.168.1.10"), "{message}");
}

#[test]
fn missing_background_guidance_preserves_only_filtered_startup_evidence() -> Result<()> {
    let home = tempfile::tempdir()?;
    fs::write(
        home.path().join("daemon-recovery.log"),
        format!(
            "[fixture] startup_checkpoint phase=daemon-store-end elapsed_ms=42\n[fixture] private-marker\n[fixture] startup_failure pid=123 attempt={} code=mobile-configuration\n",
            "a".repeat(64)
        ),
    )?;
    let panic = std::panic::catch_unwind(|| {
        assert_background_guidance(home.path(), "connection reset by peer");
    })
    .expect_err("a missing diagnostic must still fail");
    let report = panic.downcast::<String>().expect("formatted panic");
    assert!(report.contains("connection reset by peer"), "{report}");
    assert!(
        report.contains("phase=daemon-store-end elapsed_ms=42"),
        "{report}"
    );
    assert!(
        report.contains("startup_failure code=mobile-configuration"),
        "{report}"
    );
    for private in ["private-marker", "pid=", "attempt="] {
        assert!(!report.contains(private), "{report}");
    }
    Ok(())
}

fn exercise_background_failure(action: &str) -> Result<()> {
    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let temp = tempfile::Builder::new()
        .prefix("coven-start-fail-")
        .tempdir_in(base)?;
    let root = temp.path().canonicalize()?;
    let home = root.join("coven");
    for directory in [&home, &root.join("user"), &root.join("tmp")] {
        fs::create_dir(directory)?;
    }
    let mobile = home.join("mobile");
    fs::create_dir(&mobile)?;
    let config = mobile.join("gateway.json");
    let original =
        br#"{"enabled":true,"bind":"192.168.1.10:0","advertisedEndpoint":"https://192.168.1.10"}"#;
    fs::write(&config, original)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&mobile, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600))?;
    }
    let cleanup = BackgroundCleanup(&root);
    let stderr = root.join("start.stderr");
    let mut launch = OwnedChild(
        command(&root, &["daemon", action])
            .stderr(File::create(&stderr)?)
            .spawn_serialized()?,
    );
    let exit = wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?;
    assert!(!exit.success(), "invalid enabled gateway must fail startup");
    assert_eq!(fs::read(&config)?, original);
    let message = read_bounded(&stderr)?;
    assert_background_guidance(&home, &message);
    // The failure is reported only once the startup store is closed, so the
    // corrected start below cannot meet this daemon still closing it.
    let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
    let closed = log
        .find("phase=daemon-store-end")
        .context("startup store closed")?;
    let reported = log
        .find("startup_failure ")
        .context("startup failure recorded")?;
    assert!(
        closed < reported,
        "startup failure reported before its store closed"
    );

    // Explicit operator correction, retaining the rejected file for recovery.
    let rejected = mobile.join("gateway.rejected.json");
    fs::rename(&config, &rejected)?;
    let mut launch = OwnedChild(command(&root, &["daemon", action]).spawn_serialized()?);
    assert!(wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?.success());
    let output = root.join("status.json");
    let mut probe = OwnedChild(
        command(&root, &["daemon", "status", "--json"])
            .stdout(File::create(&output)?)
            .spawn_serialized()?,
    );
    assert!(wait_exit(&mut probe, Instant::now() + Duration::from_secs(30))?.success());
    let status: serde_json::Value = serde_json::from_str(&read_bounded(&output)?)?;
    assert_eq!(status["status"], "running");
    assert!(status["pid"].as_u64().is_some_and(|pid| pid > 0));
    assert_eq!(fs::read(rejected)?, original);
    drop(cleanup);
    #[cfg(unix)]
    assert!(!home.join("coven.sock").exists());
    Ok(())
}

#[test]
fn background_start_reports_configuration_correction_and_recovers() -> Result<()> {
    exercise_background_failure("start")
}

#[test]
fn background_restart_reports_configuration_correction_and_recovers() -> Result<()> {
    exercise_background_failure("restart")
}

// Invoked in a child test process so the parent can inspect the exact failure
// report produced by both Result propagation and assertion unwinding.
#[test]
fn startup_failure_report_fixture() -> Result<()> {
    let Ok(mode) = std::env::var("COVEN_TEST_STARTUP_FAILURE_REPORT") else {
        return Ok(());
    };
    exercise_startup_with(true, false, |home, daemon| {
        let status = wait_exit(daemon, Instant::now() + Duration::from_secs(30))?;
        assert!(!status.success(), "invalid mobile fixture should exit");
        // The daemon has exited and been reaped before this injected failure.
        // Include arbitrary text to prove that failure output uses the filter.
        writeln!(
            fs::OpenOptions::new()
                .append(true)
                .open(home.join("daemon-recovery.log"))?,
            "[synthetic] private-marker-must-stay-out-of-failure-report"
        )?;
        if mode == "unwind" {
            panic!("synthetic assertion failure before phase validation");
        }
        anyhow::bail!("synthetic early error before phase validation")
    })
}

#[test]
fn early_errors_and_unwinds_report_only_bounded_startup_checkpoints() -> Result<()> {
    let temp = tempfile::tempdir()?;
    // Windows creates the nested fixture beneath the isolated TEMP/TMP path.
    // Unix uses /tmp directly, so it cannot expose this missing-directory error.
    fs::create_dir(temp.path().join("tmp"))?;
    for mode in ["early-error", "unwind"] {
        let output = temp.path().join(format!("{mode}.stderr"));
        let child = command(temp.path(), &[]);
        // Reuse the isolated environment, replacing only the executable/args.
        // Command has no program setter, so carry its explicit environment over.
        let mut fixture = Command::new(std::env::current_exe()?);
        fixture
            .env_clear()
            .envs(
                child
                    .get_envs()
                    .filter_map(|(key, value)| value.map(|value| (key, value))),
            )
            .env("COVEN_TEST_STARTUP_FAILURE_REPORT", mode)
            .args(["--exact", "startup_failure_report_fixture", "--nocapture"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(&output)?);
        let mut fixture = OwnedChild(fixture.spawn_serialized()?);
        let status = wait_exit(&mut fixture, Instant::now() + Duration::from_secs(30))?;
        assert!(!status.success(), "injected fixture must still fail");
        let report = read_bounded(&output)?;
        assert!(
            report.contains("startup exercise failed elapsed_ms="),
            "{report}"
        );
        assert!(
            report.contains("startup_checkpoint phase=automations-scheduler-end"),
            "{report}"
        );
        assert!(!report.contains("phase=mobile-gateway-end"), "{report}");
        assert!(
            !report.contains("private-marker-must-stay-out-of-failure-report"),
            "{report}"
        );
    }
    Ok(())
}

#[test]
fn unknown_psyche_adjunct_refuses_startup_without_mutating_the_store() -> Result<()> {
    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    let temp = tempfile::Builder::new()
        .prefix("coven-schema-")
        .tempdir_in(base)?;
    let root = temp.path().canonicalize()?;
    let home = root.join("coven");
    for directory in [&home, &root.join("user"), &root.join("tmp")] {
        fs::create_dir(directory)?;
    }
    let database = home.join("coven.sqlite3");
    rusqlite::Connection::open(&database)?.execute_batch(
        "CREATE TABLE automation_psyche_private_marker_v2(evidence TEXT);
         INSERT INTO automation_psyche_private_marker_v2 VALUES ('private-marker');",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
    }
    let original = fs::read(&database)?;
    let _cleanup = BackgroundCleanup(&root);
    let stderr = root.join("start.stderr");
    let mut launch = OwnedChild(
        command(&root, &["daemon", "start"])
            .stderr(File::create(&stderr)?)
            .spawn_serialized()?,
    );
    assert!(!wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?.success());
    assert_eq!(fs::read(database)?, original);
    assert!(!home.join("daemon.json").exists());
    let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
    let message = read_bounded(&stderr)?;
    assert!(
        !log.contains("private")
            && !message.contains("private_marker")
            && !message.contains("private-marker")
    );
    assert!(log.contains("code=psyche-schema-unsupported"));
    assert!(
        message.contains("psyche-schema-unsupported") && message.contains("pre-upgrade backup")
    );
    Ok(())
}

#[cfg(any(unix, windows))]
#[test]
fn real_listener_hands_off_one_slot_then_rejects_sustained_overload() -> Result<()> {
    exercise_daemon(
        false,
        false,
        |_, _| Ok(()),
        |home, daemon| {
            let status: serde_json::Value =
                serde_json::from_slice(&fs::read(home.join("daemon.json"))?)?;
            let socket = status["socket"]
                .as_str()
                .context("missing local endpoint")?;
            #[cfg(unix)]
            let connect = || std::os::unix::net::UnixStream::connect(socket);
            #[cfg(windows)]
            let connect = || -> Result<interprocess::local_socket::Stream> {
                use interprocess::{
                    local_socket::{prelude::*, ConnectOptions, GenericNamespaced},
                    ConnectWaitMode,
                };
                Ok(ConnectOptions::new()
                    .name(socket.to_ns_name::<GenericNamespaced>()?)
                    .wait_mode(ConnectWaitMode::Timeout(Duration::from_secs(3)))
                    .connect_sync()?)
            };
            let partial = || -> Result<_> {
                let mut stream = connect()?;
                stream.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: localhost\r\n")?;
                Ok(stream)
            };
            // Responses are read off-thread so even a stalled pipe has a test deadline.
            let probe = || -> Result<_> {
                let mut stream = partial()?;
                stream.write_all(b"\r\n")?;
                let (send, recv) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    let mut prefix = [0; 12];
                    let ok = stream.read_exact(&mut prefix).is_ok() && prefix == *b"HTTP/1.1 200";
                    let _ = send.send(ok);
                });
                Ok(recv)
            };
            let guard = Duration::from_secs(5);
            let mut held = (0..64).map(|_| partial()).collect::<Result<Vec<_>>>()?;
            let next = probe()?;
            // A complete request behind 64 unfinished headers must remain pending,
            // neither served by a 65th worker nor rejected at the old limit.
            assert_eq!(
                next.recv_timeout(Duration::from_millis(100)),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            );
            drop(held.pop());
            assert!(next.recv_timeout(guard)?);
            held.push(partial()?);
            assert!(!probe()?.recv_timeout(guard)?);
            // Complete overload may close the socket before the write completes.
            if let Ok(extra) = probe() {
                assert!(!extra.recv_timeout(guard)?);
            }
            drop(held.pop());
            // The listener can take a moment to observe the returning permit.
            let deadline = Instant::now() + guard;
            loop {
                if let Ok(recovered) = probe() {
                    if recovered.recv_timeout(guard)? {
                        break;
                    }
                }
                anyhow::ensure!(Instant::now() < deadline, "listener never recovered");
            }
            // Shutdown must not wait for partial request bodies to drain.
            let root = home.parent().context("missing test root")?;
            let mut stop = OwnedChild(command(root, &["daemon", "stop"]).spawn_serialized()?);
            let deadline = Instant::now() + guard;
            assert!(wait_exit(&mut stop, deadline)?.success());
            assert!(wait_exit(daemon, deadline)?.success());
            drop(held);
            Ok(())
        },
    )
}

#[test]
fn unreadable_corrupt_and_permission_denied_stores_report_typed_startup_diagnostics() -> Result<()>
{
    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };

    // 1. Exact issue #2325 synthetic unreadable store (4,096 ASCII 'A' bytes).
    {
        let temp = tempfile::Builder::new()
            .prefix("coven-notadb-")
            .tempdir_in(&base)?;
        let root = temp.path().canonicalize()?;
        let home = root.join("coven");
        for directory in [&home, &root.join("user"), &root.join("tmp")] {
            fs::create_dir(directory)?;
        }
        let database = sqlite_store_fixtures::create_synthetic_unreadable_store(&home)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
        }
        let digest = sqlite_store_fixtures::sha256_file(&database)?;
        let _cleanup = BackgroundCleanup(&root);
        let stderr = root.join("start.stderr");
        let mut launch = OwnedChild(
            command(&root, &["daemon", "start"])
                .stderr(File::create(&stderr)?)
                .spawn_serialized()?,
        );
        let status = wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?;
        assert!(!status.success(), "unreadable store must fail daemon start");
        assert_eq!(sqlite_store_fixtures::sha256_file(&database)?, digest);
        assert!(!home.join("daemon.json").exists());
        #[cfg(unix)]
        assert!(!home.join("coven.sock").exists());

        let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
        let message = read_bounded(&stderr)?;
        assert!(log.contains("code=store-not-a-database"), "{log}");
        assert!(message.contains("store-not-a-database"), "{message}");
        assert!(message.contains("SQLite error 26"), "{message}");
        assert!(message.contains("preserve coven.sqlite3"), "{message}");
        assert!(
            !message.contains(&root.display().to_string()),
            "startup error must not leak profile path: {message}"
        );
        assert!(!log.contains(&root.display().to_string()), "{log}");
    }

    // 2. Corrupt SQLite B-tree store (SQLite error 11) with private row marker.
    {
        let temp = tempfile::Builder::new()
            .prefix("coven-corrupt-")
            .tempdir_in(&base)?;
        let root = temp.path().canonicalize()?;
        let home = root.join("coven");
        for directory in [&home, &root.join("user"), &root.join("tmp")] {
            fs::create_dir(directory)?;
        }
        let marker = "private-corrupt-daemon-row";
        let database = sqlite_store_fixtures::create_corrupt_sqlite_store(&home, marker)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
        }
        let digest = sqlite_store_fixtures::sha256_file(&database)?;
        let _cleanup = BackgroundCleanup(&root);
        let stderr = root.join("start.stderr");
        let mut launch = OwnedChild(
            command(&root, &["daemon", "start"])
                .stderr(File::create(&stderr)?)
                .spawn_serialized()?,
        );
        let status = wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?;
        assert!(!status.success(), "corrupt store must fail daemon start");
        assert_eq!(sqlite_store_fixtures::sha256_file(&database)?, digest);
        assert!(!home.join("daemon.json").exists());

        let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
        let message = read_bounded(&stderr)?;
        assert!(log.contains("code=store-corrupt"), "{log}");
        assert!(message.contains("store-corrupt"), "{message}");
        assert!(message.contains("SQLite error 11"), "{message}");
        assert!(message.contains("preserve coven.sqlite3"), "{message}");
        for private in [marker, "synthetic_private_rows"] {
            assert!(!log.contains(private), "{log}");
            assert!(!message.contains(private), "{message}");
        }
    }

    // 3. Permission-denied store (`chmod 000`, Unix non-root).
    #[cfg(unix)]
    if unsafe { libc::geteuid() } != 0 {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::Builder::new()
            .prefix("coven-perm-")
            .tempdir_in(&base)?;
        let root = temp.path().canonicalize()?;
        let home = root.join("coven");
        for directory in [&home, &root.join("user"), &root.join("tmp")] {
            fs::create_dir(directory)?;
        }
        let database =
            sqlite_store_fixtures::create_healthy_wal_store(&home, "private-perm-daemon-row")?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let digest = sqlite_store_fixtures::sha256_file(&database)?;
        let guard = sqlite_store_fixtures::PermissionRestoreGuard::restrict(
            database.clone(),
            0o000,
            0o600,
        )?;
        let _cleanup = BackgroundCleanup(&root);
        let stderr = root.join("start.stderr");
        let mut launch = OwnedChild(
            command(&root, &["daemon", "start"])
                .stderr(File::create(&stderr)?)
                .spawn_serialized()?,
        );
        let status = wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?;
        drop(guard);
        assert!(
            !status.success(),
            "permission-denied store must fail daemon start"
        );
        assert_eq!(sqlite_store_fixtures::sha256_file(&database)?, digest);
        assert!(!home.join("daemon.json").exists());

        let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
        let message = read_bounded(&stderr)?;
        assert!(log.contains("code=store-permission-denied"), "{log}");
        assert!(message.contains("store-permission-denied"), "{message}");
        assert!(message.contains("preserve coven.sqlite3"), "{message}");
        assert!(!message.contains("private-perm-daemon-row"), "{message}");
    }

    Ok(())
}

/// Hang guard for a child that never reports its blocked store open. It is not
/// a startup budget: a throttled macOS host needed about 10 s.
const STORE_BUSY_REPORT_LIMIT: Duration = Duration::from_secs(45);

#[test]
fn write_locked_wal_store_startup_timeout_handles_both_lock_release_timings() -> Result<()> {
    use rusqlite::{Connection, ErrorCode};

    let base = if cfg!(unix) {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };

    for release_immediately in [true, false] {
        let temp = tempfile::Builder::new()
            .prefix("coven-busy-")
            .tempdir_in(&base)?;
        let root = temp.path().canonicalize()?;
        let home = root.join("coven");
        for directory in [&home, &root.join("user"), &root.join("tmp")] {
            fs::create_dir(directory)?;
        }
        let _cleanup = BackgroundCleanup(&root);

        // Initialize and stop a healthy daemon first so `coven.sqlite3` is a
        // real WAL-mode Coven store.
        let mut init_start = OwnedChild(command(&root, &["daemon", "start"]).spawn_serialized()?);
        assert!(
            wait_exit(&mut init_start, Instant::now() + Duration::from_secs(30))?.success(),
            "healthy baseline daemon start must succeed"
        );
        let mut init_stop = OwnedChild(command(&root, &["daemon", "stop"]).spawn_serialized()?);
        assert!(
            wait_exit(&mut init_stop, Instant::now() + Duration::from_secs(30))?.success(),
            "healthy baseline daemon stop must succeed"
        );

        let database = home.join(sqlite_store_fixtures::STORE_FILE_NAME);
        let writer = Connection::open(&database)?;
        writer.execute_batch("BEGIN IMMEDIATE;")?;

        // Confirm a second writer receives SQLITE_BUSY (code 5).
        let second_writer = Connection::open(&database)?;
        second_writer.busy_timeout(Duration::from_millis(50))?;
        let busy_err = second_writer
            .execute_batch("BEGIN IMMEDIATE;")
            .expect_err("second writer must observe SQLITE_BUSY while write lock is held");
        assert_eq!(busy_err.sqlite_error_code(), Some(ErrorCode::DatabaseBusy));
        drop(second_writer);

        // Issue one daemon start while the write lock is held across the 5 s
        // startup deadline.
        let stderr = root.join("busy-start.stderr");
        let mut launch = OwnedChild(
            command(&root, &["daemon", "start"])
                .stderr(File::create(&stderr)?)
                .spawn_serialized()?,
        );
        let exit = wait_exit(&mut launch, Instant::now() + Duration::from_secs(30))?;
        assert!(
            !exit.success(),
            "write-locked daemon start must fail once the startup budget expires"
        );
        let message = read_bounded(&stderr)?;
        assert!(
            message.contains("coven daemon status"),
            "timeout must direct checking daemon status before retrying: {message}"
        );
        assert!(
            !message.contains("store-not-a-database") && !message.contains("store-corrupt"),
            "busy lock must never falsely claim store corruption: {message}"
        );
        assert!(!message.contains("coven reset") && !message.contains("rm "));

        if release_immediately {
            writer.execute_batch("ROLLBACK;")?;
            drop(writer);
            // Allow any late-starting child to finish becoming healthy, then
            // stop cleanly via `coven daemon stop` if running.
            let observe_deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < observe_deadline {
                let status_out = root.join("status.json");
                let mut probe = OwnedChild(
                    command(&root, &["daemon", "status", "--json"])
                        .stdout(File::create(&status_out)?)
                        .spawn_serialized()?,
                );
                if wait_exit(&mut probe, Instant::now() + Duration::from_secs(10))?.success() {
                    let parsed: serde_json::Value =
                        serde_json::from_str(&read_bounded(&status_out)?)?;
                    if parsed["status"] == "running" {
                        let mut stop =
                            OwnedChild(command(&root, &["daemon", "stop"]).spawn_serialized()?);
                        assert!(
                            wait_exit(&mut stop, Instant::now() + Duration::from_secs(30))?
                                .success()
                        );
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        } else {
            // Hold the lock until the child itself reports SQLITE_BUSY, then
            // release. SQLite's busy handler adds up the delays it asked for,
            // not the time that passed, so a runner that oversleeps stretches
            // the child's 5 s budget well past 5 s. Releasing after a fixed
            // delay let that child take the lock and start (#2359).
            let observe_deadline = Instant::now() + STORE_BUSY_REPORT_LIMIT;
            let mut saw_store_busy = false;
            while Instant::now() < observe_deadline {
                if let Ok(log) = fs::read_to_string(home.join("daemon-recovery.log")) {
                    if log.contains("code=store-busy") {
                        saw_store_busy = true;
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            writer.execute_batch("ROLLBACK;")?;
            drop(writer);
            assert!(
                saw_store_busy,
                "child failing on prolonged write lock must record code=store-busy"
            );
            let log = fs::read_to_string(home.join("daemon-recovery.log"))?;
            assert!(
                !log.contains("code=store-corrupt") && !log.contains("code=store-not-a-database"),
                "prolonged write lock must never record corruption: {log}"
            );
            let status_out = root.join("status.json");
            let mut probe = OwnedChild(
                command(&root, &["daemon", "status", "--json"])
                    .stdout(File::create(&status_out)?)
                    .spawn_serialized()?,
            );
            let _ = wait_exit(&mut probe, Instant::now() + Duration::from_secs(10))?;
            if let Ok(parsed) =
                serde_json::from_str::<serde_json::Value>(&read_bounded(&status_out)?)
            {
                assert_ne!(
                    parsed["status"], "running",
                    "daemon must remain stopped after prolonged write lock"
                );
            }
        }

        sqlite_store_fixtures::assert_sqlite_integrity_ok(&database)?;
    }

    Ok(())
}
