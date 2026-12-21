use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sysinfo::{Pid, ProcessesToUpdate, System};

#[path = "../src/child_descriptors.rs"]
mod child_descriptors;
#[path = "../src/setup/mod.rs"]
mod setup;

use setup::{claude, codex, copilot};
use setup::{
    render_human, run_setup, Clock, CommandSpec, Confirmer, ConsentDecision, ConsentRequest,
    ExecutableDiscovery, LaunchRequest, Outcome, ProcessExit, ProcessLauncher, ProviderDescriptor,
    ProviderId, ResolvedExecutable, RunningProcess, Selector, SetupError, SetupMode, SetupOptions,
    SetupRuntime, SystemClock, SystemExecutableDiscovery, SystemProcessLauncher, TerminalState,
};

/// Every launch in this binary goes through setup's test-build spawn lock, the
/// same one `SystemProcessLauncher` and the version probe take, so no test's
/// half-made pipe leaks into another test's child (coven#1843).
trait SerializedSpawn {
    fn spawn_serialized(&mut self) -> io::Result<std::process::Child>;
    /// `output()` with its defaults (stdin null, stdout and stderr piped),
    /// spawned under the lock and waited on outside it.
    fn output_serialized(&mut self) -> io::Result<std::process::Output>;
    /// `status()` with its default (inherited stdio), spawned under the lock
    /// and waited on outside it.
    #[cfg(unix)]
    fn status_serialized(&mut self) -> io::Result<std::process::ExitStatus>;
}

impl SerializedSpawn for Command {
    fn spawn_serialized(&mut self) -> io::Result<std::process::Child> {
        setup::process::spawn_serialized(self)
    }

    fn output_serialized(&mut self) -> io::Result<std::process::Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_serialized()?
            .wait_with_output()
    }

    #[cfg(unix)]
    fn status_serialized(&mut self) -> io::Result<std::process::ExitStatus> {
        self.spawn_serialized()?.wait()
    }
}

fn coven_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_coven"))
}

fn test_tempdir() -> Result<tempfile::TempDir> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/setup-cli-tests");
    fs::create_dir_all(&root)?;
    Ok(tempfile::Builder::new().prefix("setup-").tempdir_in(root)?)
}

/// Writes a fixture script that the test later executes.
///
/// Other tests in this binary spawn processes concurrently. A child forked
/// while `fs::write` still held the script open for writing keeps a copy of
/// that descriptor until its own exec, and executing the script in that window
/// fails with ETXTBSY (coven#1730). Writing through a short-lived shell leaves
/// this process with no writable descriptor for the script, so no concurrent
/// fork can copy one. Callers still set the mode the case needs.
#[cfg(unix)]
fn write_script(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;

    let status = Command::new("/bin/sh")
        .args(["-c", "printf '%s' \"$2\" > \"$1\"", "write-script"])
        .arg(path)
        .arg(std::ffi::OsStr::from_bytes(contents.as_ref()))
        .stdin(Stdio::null())
        .status_serialized()
        .with_context(|| format!("spawning the writer for {}", path.display()))?;
    anyhow::ensure!(
        status.success(),
        "writing fixture script {} failed: {status}",
        path.display()
    );
    Ok(())
}

fn descriptor(id: ProviderId) -> ProviderDescriptor {
    ProviderDescriptor::new(
        id,
        format!("fake-{}", id.as_str()),
        "Install this CLI only from its official provider documentation.",
    )
    .with_login(CommandSpec::new(["login"]))
    .with_verification(CommandSpec::new(["verify"]))
}

// Positive subprocess cases assert I/O, privacy, and isolation, not startup speed.
// Cold helpers exceeded two seconds under parallel load; deadline tests override this guard.
const POSITIVE_PROCESS_HANG_GUARD: Duration = Duration::from_secs(30);

fn options(selector: Selector) -> SetupOptions {
    SetupOptions {
        selector,
        mode: SetupMode::Login,
        timeout: POSITIVE_PROCESS_HANG_GUARD,
        report_json: None,
        candidate_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
    }
}

fn compile_setup_provider_probe(root: &Path) -> Result<PathBuf> {
    let executable = root.join(if cfg!(windows) {
        "setup-provider-probe.exe"
    } else {
        "setup-provider-probe"
    });
    let source =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/setup_provider_probe.rs");
    let rustc = std::env::var_os("RUSTC")
        .unwrap_or_else(|| OsString::from(if cfg!(windows) { "rustc.exe" } else { "rustc" }));
    let output = Command::new(rustc)
        .arg("--edition=2021")
        .arg("-o")
        .arg(&executable)
        .arg(source)
        .output_serialized()
        .context("compile setup provider probe")?;
    anyhow::ensure!(
        output.status.success(),
        "setup provider probe failed to compile:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(executable)
}

// Compile outside the production probe deadline, once per test binary. Each
// private copy keeps the real canonical filename, banner and observations.
#[cfg(unix)]
fn install_report_provider(executable: &Path, banner: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::OnceLock;

    static PROBE: OnceLock<Result<Vec<u8>>> = OnceLock::new();
    let bytes = PROBE
        .get_or_init(|| {
            let temp = test_tempdir()?;
            Ok(fs::read(compile_setup_provider_probe(temp.path())?)?)
        })
        .as_ref()
        .map_err(|err| anyhow::anyhow!("{err:#}"))?;

    // Keep the writable executable descriptor out of concurrent forks (#1730).
    setup::process::launch_serialized(|| fs::write(executable, bytes))?;
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;
    fs::write(executable.with_file_name("version-banner"), banner)?;
    Ok(())
}

fn parse_provider(value: &str) -> Result<ProviderId> {
    match value {
        "codex" => Ok(ProviderId::Codex),
        "claude" => Ok(ProviderId::Claude),
        "copilot" => Ok(ProviderId::Copilot),
        other => anyhow::bail!("unsupported matrix provider {other}"),
    }
}

fn provider_selector(provider: ProviderId) -> Selector {
    match provider {
        ProviderId::Codex => Selector::Codex,
        ProviderId::Claude => Selector::Claude,
        ProviderId::Copilot => Selector::Copilot,
    }
}

fn provider_label(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "Codex",
        ProviderId::Claude => "Claude Code",
        ProviderId::Copilot => "GitHub Copilot CLI",
    }
}

fn expected_verification_args(provider: ProviderId) -> &'static str {
    match provider {
        ProviderId::Codex => "exec\n--skip-git-repo-check\n--color\nnever\n--\nReply with OK.",
        ProviderId::Claude => "--print\n--\nReply with OK.",
        ProviderId::Copilot => "--no-color\n--prompt=Reply with OK.",
    }
}

fn process_is_running_cross_platform(pid: u32) -> bool {
    let pid = Pid::from_u32(pid);
    let mut system = System::new().expect("initialize process inspection");
    system.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    system.process(pid).is_some()
}

fn wait_for_process_stop(pid: u32, label: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    while process_is_running_cross_platform(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    anyhow::ensure!(
        !process_is_running_cross_platform(pid),
        "{label} pid {pid} remained alive"
    );
    Ok(())
}

#[test]
fn setup_cli_parses_all_selectors_and_verification_modes() -> Result<()> {
    for selector in ["codex", "claude", "copilot", "all"] {
        let output = Command::new(coven_bin())
            .args(["setup", selector, "--help"])
            .output_serialized()?;
        assert!(
            output.status.success(),
            "selector {selector} was rejected:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let invalid = Command::new(coven_bin())
        .args(["setup", "other"])
        .output_serialized()?;
    assert!(!invalid.status.success());

    let conflicting = Command::new(coven_bin())
        .args(["setup", "codex", "--verify", "--verify-only"])
        .output_serialized()?;
    assert!(!conflicting.status.success());

    let report_without_verification = Command::new(coven_bin())
        .args(["setup", "codex", "--report-json", "report.json"])
        .output_serialized()?;
    assert!(!report_without_verification.status.success());
    Ok(())
}

#[test]
fn setup_cli_refuses_non_tty_without_waiting_or_launching() -> Result<()> {
    let temp = test_tempdir()?;
    let output = Command::new(coven_bin())
        .args(["setup", "codex"])
        .env("COVEN_HOME", temp.path().join("home"))
        .stdin(Stdio::null())
        .output_serialized()?;

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "Codex: non_tty"
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Error:"),
        "non-TTY refusal should be a closed setup result, not an internal error"
    );
    Ok(())
}

#[test]
fn redirected_verification_reports_non_tty_without_writing_a_certificate() -> Result<()> {
    let temp = test_tempdir()?;
    let report = temp.path().join("report.json");
    let output = Command::new(coven_bin())
        .args(["setup", "codex", "--verify-only", "--report-json"])
        .arg(&report)
        .env("COVEN_HOME", temp.path().join("home"))
        .stdin(Stdio::null())
        .output_serialized()?;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("setup did not complete (non_tty). No report was written."));
    assert!(!report.exists());
    Ok(())
}

#[test]
fn redirected_setup_preserves_status_and_explains_how_to_resume() -> Result<()> {
    let temp = test_tempdir()?;
    for selector in ["codex", "claude", "copilot", "all"] {
        for mode in [None, Some("--verify"), Some("--verify-only")] {
            let output = Command::new(coven_bin())
                .args(["setup", selector])
                .args(mode)
                .env("COVEN_HOME", temp.path().join("home"))
                .output_serialized()?;
            assert_eq!(output.status.code(), Some(1));
            let stdout = String::from_utf8(output.stdout)?;
            let expected = match selector {
                "codex" => "Codex: non_tty",
                "claude" => "Claude Code: non_tty",
                "copilot" => "GitHub Copilot CLI: non_tty",
                _ => "Codex: non_tty\nClaude Code: non_tty\nGitHub Copilot CLI: non_tty",
            };
            assert_eq!(stdout.trim(), expected);
            let hint = String::from_utf8(output.stderr)?;
            assert_eq!(hint.matches("interactive terminal").count(), 1, "{hint}");
            assert!(hint.contains("No provider ran"), "{hint}");
            assert!(hint.contains("coven doctor"), "{hint}");
            assert!(!hint.contains("--verify"), "{hint}");
        }
    }
    Ok(())
}

#[test]
fn unregistered_provider_is_rejected_before_runtime_actions() -> Result<()> {
    let providers = [codex::descriptor()];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let error = run_setup(&options(Selector::Claude), &providers, &mut runtime)
        .expect_err("an unregistered provider must fail explicitly");

    assert!(matches!(error, SetupError::UnsupportedProvider));
    assert!(discovery.calls.borrow().is_empty());
    assert!(confirmer.requests.is_empty());
    assert!(launcher.launches.is_empty());
    Ok(())
}

#[test]
fn codex_provider_launches_exact_login_command() -> Result<()> {
    let provider = codex::descriptor();
    let providers = [provider];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(confirmer.requests.len(), 1);
    assert_eq!(confirmer.requests[0].command, "codex login");
    assert_eq!(launcher.launches.len(), 1);
    assert_eq!(
        launcher.launches[0].executable,
        PathBuf::from("/fixture/codex")
    );
    assert_eq!(launcher.launches[0].args, vec![OsString::from("login")]);
    Ok(())
}

#[test]
fn codex_provider_preserves_failure_and_cancellation_outcomes() -> Result<()> {
    assert_eq!(
        run_codex(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(7),
        )?
        .0,
        Outcome::ProviderFailed
    );
    assert_eq!(
        run_codex(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::signalled(),
        )?
        .0,
        Outcome::Cancelled
    );
    Ok(())
}

#[test]
fn codex_provider_handles_missing_declined_and_non_tty_without_launching() -> Result<()> {
    let (outcome, launches, rendered) = run_codex(
        FixedTerminal(true),
        None,
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NotInstalled);
    assert_eq!(launches, 0);
    assert_eq!(
        rendered,
        format!("Codex: not_installed\n{}\n", codex::INSTALL_GUIDANCE)
    );

    let (outcome, launches, _) = run_codex(
        FixedTerminal(true),
        Some("1.2.3"),
        ConsentDecision::Declined,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::Declined);
    assert_eq!(launches, 0);

    let (outcome, launches, _) = run_codex(
        FixedTerminal(false),
        Some("1.2.3"),
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NonTty);
    assert_eq!(launches, 0);
    Ok(())
}

#[test]
fn claude_provider_launches_exact_auth_login_command_and_never_doctor() -> Result<()> {
    let provider = claude::descriptor();
    let providers = [provider];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Claude), &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(confirmer.requests.len(), 1);
    assert_eq!(confirmer.requests[0].command, "claude auth login");
    assert!(!confirmer.requests[0].command.contains("doctor"));
    assert_eq!(launcher.launches.len(), 1);
    assert_eq!(
        launcher.launches[0].executable,
        PathBuf::from("/fixture/claude")
    );
    assert_eq!(
        launcher.launches[0].args,
        vec![OsString::from("auth"), OsString::from("login")]
    );
    assert!(!launcher.launches[0]
        .args
        .iter()
        .any(|argument| argument == "doctor"));
    Ok(())
}

#[test]
fn claude_provider_preserves_failure_and_cancellation_outcomes() -> Result<()> {
    assert_eq!(
        run_claude(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(7),
        )?
        .0,
        Outcome::ProviderFailed
    );
    assert_eq!(
        run_claude(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::signalled(),
        )?
        .0,
        Outcome::Cancelled
    );
    Ok(())
}

#[test]
fn claude_provider_handles_missing_declined_and_non_tty_without_launching() -> Result<()> {
    let (outcome, launches, rendered) = run_claude(
        FixedTerminal(true),
        None,
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NotInstalled);
    assert_eq!(launches, 0);
    assert_eq!(
        rendered,
        format!("Claude Code: not_installed\n{}\n", claude::INSTALL_GUIDANCE)
    );
    assert!(rendered.contains("claude auth login"));
    assert!(!rendered.contains("claude doctor"));

    let (outcome, launches, _) = run_claude(
        FixedTerminal(true),
        Some("1.2.3"),
        ConsentDecision::Declined,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::Declined);
    assert_eq!(launches, 0);

    let (outcome, launches, _) = run_claude(
        FixedTerminal(false),
        Some("1.2.3"),
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NonTty);
    assert_eq!(launches, 0);
    Ok(())
}

#[test]
fn copilot_provider_launches_exact_login_command() -> Result<()> {
    let provider = copilot::descriptor();
    let providers = [provider];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Copilot), &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(confirmer.requests.len(), 1);
    assert_eq!(confirmer.requests[0].command, "copilot login");
    assert_eq!(launcher.launches.len(), 1);
    assert_eq!(
        launcher.launches[0].executable,
        PathBuf::from("/fixture/copilot")
    );
    assert_eq!(launcher.launches[0].args, vec![OsString::from("login")]);
    Ok(())
}

#[test]
fn copilot_provider_preserves_failure_and_cancellation_outcomes() -> Result<()> {
    assert_eq!(
        run_copilot(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(7),
        )?
        .0,
        Outcome::ProviderFailed
    );
    assert_eq!(
        run_copilot(
            FixedTerminal(true),
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::signalled(),
        )?
        .0,
        Outcome::Cancelled
    );
    Ok(())
}

#[test]
fn copilot_provider_handles_missing_declined_and_non_tty_without_launching() -> Result<()> {
    let (outcome, launches, rendered) = run_copilot(
        FixedTerminal(true),
        None,
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NotInstalled);
    assert_eq!(launches, 0);
    assert_eq!(
        rendered,
        format!(
            "GitHub Copilot CLI: not_installed\n{}\n",
            copilot::INSTALL_GUIDANCE
        )
    );
    assert!(rendered.contains("copilot login"));

    let (outcome, launches, _) = run_copilot(
        FixedTerminal(true),
        Some("1.2.3"),
        ConsentDecision::Declined,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::Declined);
    assert_eq!(launches, 0);

    let (outcome, launches, _) = run_copilot(
        FixedTerminal(false),
        Some("1.2.3"),
        ConsentDecision::Accepted,
        LaunchBehavior::exit(0),
    )?;
    assert_eq!(outcome, Outcome::NonTty);
    assert_eq!(launches, 0);
    Ok(())
}

#[test]
fn all_discovers_and_confirms_each_provider_once_before_launch() -> Result<()> {
    let providers = [
        descriptor(ProviderId::Codex),
        descriptor(ProviderId::Claude),
        descriptor(ProviderId::Copilot),
    ];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([
        ConsentDecision::Accepted,
        ConsentDecision::Accepted,
        ConsentDecision::Accepted,
    ]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([
        LaunchBehavior::exit(0),
        LaunchBehavior::exit(0),
        LaunchBehavior::exit(0),
    ]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::All), &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(
        summary
            .results
            .iter()
            .map(|result| (result.provider, result.outcome))
            .collect::<Vec<_>>(),
        vec![
            (ProviderId::Codex, Outcome::Completed),
            (ProviderId::Claude, Outcome::Completed),
            (ProviderId::Copilot, Outcome::Completed),
        ]
    );
    assert_eq!(
        discovery.calls.borrow().as_slice(),
        &[ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot]
    );
    assert_eq!(confirmer.requests.len(), 3);
    assert_eq!(launcher.launches.len(), 3);
    for ((request, launch), provider) in confirmer.requests.iter().zip(&launcher.launches).zip([
        ProviderId::Codex,
        ProviderId::Claude,
        ProviderId::Copilot,
    ]) {
        assert_eq!(request.provider, provider);
        assert_eq!(request.command, format!("fake-{} login", provider.as_str()));
        assert_eq!(launch.args, vec![OsString::from("login")]);
    }
    Ok(())
}

#[test]
fn every_provider_preserves_the_complete_failure_and_tty_matrix() -> Result<()> {
    for provider in [ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot] {
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::exit(0),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::Completed
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                false,
                ConsentDecision::Accepted,
                LaunchBehavior::exit(0),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::NotInstalled
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Declined,
                LaunchBehavior::exit(0),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::Declined
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Cancelled,
                LaunchBehavior::exit(0),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::Cancelled
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::exit(17),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::ProviderFailed
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::signalled(),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::Cancelled
        );
        let terminated = Rc::new(Cell::new(false));
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                true,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::never(Rc::clone(&terminated)),
                Duration::from_millis(25),
            )?
            .0,
            Outcome::TimedOut
        );
        assert!(
            terminated.get(),
            "{} timed-out process tree was not terminated",
            provider.as_str()
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::Login,
                false,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::exit(0),
                Duration::from_secs(2),
            )?,
            (Outcome::NonTty, 0)
        );
        assert_eq!(
            run_provider_matrix_case(
                provider,
                SetupMode::VerifyOnly,
                true,
                true,
                ConsentDecision::Accepted,
                LaunchBehavior::exit(17),
                Duration::from_secs(2),
            )?
            .0,
            Outcome::VerificationFailed
        );
    }
    Ok(())
}

#[test]
fn all_preserves_order_and_mixed_outcomes_without_result_loss() -> Result<()> {
    let providers = [
        codex::descriptor(),
        claude::descriptor(),
        copilot::descriptor(),
    ];
    let discovery = FakeDiscovery {
        entries: vec![
            (
                ProviderId::Codex,
                Some(ResolvedExecutable {
                    path: PathBuf::from("/fixture/codex"),
                    version: None,
                }),
            ),
            (ProviderId::Claude, None),
            (
                ProviderId::Copilot,
                Some(ResolvedExecutable {
                    path: PathBuf::from("/fixture/copilot"),
                    version: None,
                }),
            ),
        ],
        calls: RefCell::new(Vec::new()),
    };
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted, ConsentDecision::Declined]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::All), &providers, &mut runtime)?;

    assert_eq!(
        summary
            .results
            .iter()
            .map(|result| (result.provider, result.outcome))
            .collect::<Vec<_>>(),
        vec![
            (ProviderId::Codex, Outcome::Completed),
            (ProviderId::Claude, Outcome::NotInstalled),
            (ProviderId::Copilot, Outcome::Declined),
        ]
    );
    assert_eq!(
        discovery.calls.borrow().as_slice(),
        &[ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot]
    );
    assert_eq!(confirmer.requests.len(), 2);
    assert_eq!(launcher.launches.len(), 1);
    Ok(())
}

#[test]
fn verification_after_login_requires_a_second_explicit_consent() -> Result<()> {
    let providers = [descriptor(ProviderId::Codex)];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted, ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0), LaunchBehavior::exit(0)]);
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::LoginAndVerify;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(confirmer.requests.len(), 2);
    assert_eq!(confirmer.requests[0].action, setup::SetupAction::Login);
    assert_eq!(
        confirmer.requests[1].action,
        setup::SetupAction::Verification
    );
    assert!(
        confirmer.requests[1].notice.contains("network access")
            && confirmer.requests[1].notice.contains("usage or cost"),
        "verification consent must disclose network and cost: {:?}",
        confirmer.requests[1]
    );
    assert_eq!(launcher.launches.len(), 2);
    Ok(())
}

#[test]
fn verify_only_uses_adapter_commands_and_ephemeral_coven_state() -> Result<()> {
    let providers = [
        codex::descriptor(),
        claude::descriptor(),
        copilot::descriptor(),
    ];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([
        ConsentDecision::Accepted,
        ConsentDecision::Accepted,
        ConsentDecision::Accepted,
    ]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([
        LaunchBehavior::exit(0),
        LaunchBehavior::exit(0),
        LaunchBehavior::exit(0),
    ]);
    let mut setup_options = options(Selector::All);
    setup_options.mode = SetupMode::VerifyOnly;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert!(summary.completed());
    assert_eq!(
        confirmer
            .requests
            .iter()
            .map(|request| request.command.as_str())
            .collect::<Vec<_>>(),
        vec![
            "codex exec --skip-git-repo-check --color never -- Reply with OK.",
            "claude --print -- Reply with OK.",
            "copilot --no-color --prompt=Reply with OK.",
        ]
    );
    assert_eq!(launcher.launches.len(), 3);
    for launch in &launcher.launches {
        let cwd = launch
            .current_dir
            .as_deref()
            .context("verification must use an ephemeral working directory")?;
        let coven_home = launch
            .env_overrides
            .iter()
            .find_map(|(name, value)| (name == "COVEN_HOME").then_some(value.as_deref()).flatten())
            .context("verification must isolate COVEN_HOME")?;
        assert!(PathBuf::from(coven_home).starts_with(cwd));
        assert!(
            !cwd.exists(),
            "ephemeral verification state should be removed after the provider exits: {cwd:?}"
        );
    }
    Ok(())
}

#[test]
fn missing_executable_prints_only_the_descriptor_official_guidance() -> Result<()> {
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider.clone()];
    let discovery = FixedDiscovery(None);
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;
    let mut rendered = Vec::new();
    render_human(&summary, &mut rendered)?;
    assert_eq!(
        String::from_utf8(rendered)?,
        concat!(
            "Codex: not_installed\n",
            "Install this CLI only from its official provider documentation.\n"
        )
    );
    assert!(confirmer.requests.is_empty());
    assert!(launcher.launches.is_empty());
    Ok(())
}

#[test]
fn decline_and_non_tty_never_launch_a_provider() -> Result<()> {
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider.clone()];

    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Declined]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let declined = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;
    assert_eq!(declined.results[0].outcome, Outcome::Declined);
    assert!(launcher.launches.is_empty());

    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(false);
    let mut confirmer = FakeConfirmer::new([]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let non_tty = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;
    assert_eq!(non_tty.results[0].outcome, Outcome::NonTty);
    assert!(discovery.calls.borrow().is_empty());
    assert!(confirmer.requests.is_empty());
    assert!(launcher.launches.is_empty());
    Ok(())
}

#[test]
fn setup_classifies_the_closed_outcome_set() -> Result<()> {
    assert_eq!(
        run_single(
            SetupMode::Login,
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(0),
        )?,
        Outcome::Completed
    );
    assert_eq!(
        run_single(
            SetupMode::Login,
            None,
            ConsentDecision::Accepted,
            LaunchBehavior::exit(0),
        )?,
        Outcome::NotInstalled
    );
    assert_eq!(
        run_single(
            SetupMode::Login,
            Some("1.2.3"),
            ConsentDecision::Declined,
            LaunchBehavior::exit(0),
        )?,
        Outcome::Declined
    );
    assert_eq!(
        run_single(
            SetupMode::Login,
            Some("1.2.3"),
            ConsentDecision::Cancelled,
            LaunchBehavior::exit(0),
        )?,
        Outcome::Cancelled
    );
    assert_eq!(
        run_single(
            SetupMode::Login,
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(7),
        )?,
        Outcome::ProviderFailed
    );
    assert_eq!(
        run_single(
            SetupMode::Login,
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::signalled(),
        )?,
        Outcome::Cancelled
    );
    assert_eq!(
        run_single(
            SetupMode::VerifyOnly,
            Some("1.2.3"),
            ConsentDecision::Accepted,
            LaunchBehavior::exit(9),
        )?,
        Outcome::VerificationFailed
    );
    Ok(())
}

#[test]
fn timeout_uses_the_injected_deadline_and_cleans_the_process_tree() -> Result<()> {
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let terminated = Rc::new(Cell::new(false));
    let mut launcher = FakeLauncher::new([LaunchBehavior::never(Rc::clone(&terminated))]);
    let mut setup_options = options(Selector::Codex);
    setup_options.timeout = Duration::from_millis(25);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert_eq!(summary.results[0].outcome, Outcome::TimedOut);
    assert!(terminated.get(), "timed out child tree was not terminated");
    assert!(clock.now() >= Duration::from_millis(25));
    Ok(())
}

#[cfg(unix)]
#[test]
fn system_launcher_timeout_reaps_descendants() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_tempdir()?;
    let pid_file = temp.path().join("descendant.pid");
    let provider = ProviderDescriptor::new(
        ProviderId::Codex,
        "sh",
        "Install the shell from its official source.",
    )
    .with_login(CommandSpec::new([
        "-c",
        "sleep 30 & child=$!; printf '%s' \"$child\" > \"$1\"; wait \"$child\"",
        "setup-timeout",
        pid_file.to_str().context("test path must be valid UTF-8")?,
    ]));
    let providers = [provider];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: PathBuf::from("/bin/sh"),
        version: Some("1.0.0".to_owned()),
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    struct DescendantReadyLauncher<'a> {
        pid_file: &'a Path,
    }
    impl ProcessLauncher for DescendantReadyLauncher<'_> {
        fn launch(&mut self, request: &LaunchRequest) -> io::Result<Box<dyn RunningProcess>> {
            let mut process = SystemProcessLauncher.launch(request)?;
            // The action budget tests cleanup after a descendant exists, not
            // whether a loaded host can schedule the shell within 250 ms.
            // This is only a hang guard; early fixture exit is reported below.
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match fs::read_to_string(self.pid_file) {
                    Ok(pid) if pid.parse::<u32>().is_ok() => return Ok(process),
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
                if let Some(exit) = process.try_wait()? {
                    return Err(io::Error::other(format!(
                        "descendant fixture exited before readiness: {exit:?}"
                    )));
                }
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "descendant fixture did not announce readiness",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    let mut launcher = DescendantReadyLauncher {
        pid_file: &pid_file,
    };
    let mut setup_options = options(Selector::Codex);
    setup_options.timeout = Duration::from_millis(250);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;
    assert_eq!(summary.results[0].outcome, Outcome::TimedOut);
    let pid = fs::read_to_string(&pid_file)?
        .trim()
        .parse::<u32>()
        .context("descendant pid")?;
    wait_for_process_exit(pid)?;

    let mode = fs::metadata(temp.path())?.permissions().mode();
    assert_ne!(mode & 0o700, 0);
    Ok(())
}

#[cfg(unix)]
#[test]
fn inherited_terminal_io_stays_separate_from_the_redacted_report() -> Result<()> {
    let temp = test_tempdir()?;
    let stdout_path = temp.path().join("terminal.stdout");
    let stderr_path = temp.path().join("terminal.stderr");
    let report_path = temp.path().join("report.json");
    let private_path = temp.path().join("private");
    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "inherited_terminal_and_report_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COVEN_SETUP_INHERITED_HELPER", "1")
        .env("COVEN_SETUP_PRIVATE_PATH", &private_path)
        .env("COVEN_SETUP_REPORT_PATH", &report_path)
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&stdout_path)?)
        .stderr(fs::File::create(&stderr_path)?)
        .spawn_serialized()?;
    child
        .stdin
        .as_mut()
        .context("helper stdin")?
        .write_all(b"terminal-input\n")?;
    drop(child.stdin.take());
    let status = child.wait()?;
    assert!(
        status.success(),
        "helper failed with {status}\nstdout:\n{}\nstderr:\n{}",
        fs::read_to_string(&stdout_path).unwrap_or_default(),
        fs::read_to_string(&stderr_path).unwrap_or_default(),
    );

    let stdout = fs::read_to_string(stdout_path)?;
    let stderr = fs::read_to_string(stderr_path)?;
    assert!(
        stdout.contains("provider-stdout:terminal-input"),
        "{stdout:?}"
    );
    assert!(
        stderr.contains(&format!(
            "oauth account token model {}",
            private_path.display()
        )),
        "{stderr:?}"
    );

    let report_bytes = fs::read(&report_path)?;
    let report: serde_json::Value = serde_json::from_slice(&report_bytes)?;
    assert_eq!(report["harness"], "codex");
    assert_eq!(report["exit_class"], "completed");
    assert_eq!(report["completed"], true);
    let report_text = String::from_utf8(report_bytes)?;
    for forbidden in [
        "provider-stdout",
        "oauth",
        "account",
        "token",
        "model",
        "\u{1b}",
    ] {
        assert!(
            !report_text.contains(forbidden),
            "report leaked {forbidden:?}: {report_text}"
        );
    }
    assert!(
        !report_text.contains(&private_path.to_string_lossy().into_owned()),
        "report leaked the private path: {report_text}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn inherited_terminal_and_report_helper() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_INHERITED_HELPER").is_none() {
        return Ok(());
    }
    let report_path =
        PathBuf::from(std::env::var_os("COVEN_SETUP_REPORT_PATH").context("report path")?);
    std::env::var_os("COVEN_SETUP_PRIVATE_PATH").context("private path")?;
    let provider = ProviderDescriptor::new(
        ProviderId::Codex,
        "sh",
        "Install the shell from its official source.",
    )
    .with_verification(CommandSpec::new([
        "-c",
        concat!(
            "IFS= read -r line; ",
            "printf 'provider-stdout:%s\\n' \"$line\"; ",
            "printf 'provider-stderr:oauth account token model %s \\033[31m\\n' ",
            "\"$COVEN_SETUP_PRIVATE_PATH\" >&2"
        ),
    ]));
    let providers = [provider];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: PathBuf::from("/bin/sh"),
        version: Some("1.2.3".to_owned()),
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(report_path);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;
    render_human(&summary, &mut io::stdout().lock())?;
    assert!(summary.completed());
    Ok(())
}

#[cfg(unix)]
#[test]
fn copilot_fixture_inherits_terminal_streams_and_records_exact_login() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_tempdir()?;
    let fake_copilot = temp.path().join("copilot");
    let args_path = temp.path().join("args.txt");
    let stdout_path = temp.path().join("terminal.stdout");
    let stderr_path = temp.path().join("terminal.stderr");
    write_script(
        &fake_copilot,
        concat!(
            "#!/bin/sh\n",
            "printf '%s\\n' \"$@\" > \"$COVEN_SETUP_ARGS_PATH\"\n",
            "IFS= read -r line\n",
            "printf 'copilot-stdout:%s\\n' \"$line\"\n",
            "printf 'copilot-stderr:%s\\n' \"$line\" >&2\n",
        ),
    )?;
    let mut permissions = fs::metadata(&fake_copilot)?.permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_copilot, permissions)?;

    let mut child = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "copilot_inherited_terminal_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COVEN_SETUP_COPILOT_HELPER", "1")
        .env("COVEN_SETUP_COPILOT_PATH", &fake_copilot)
        .env("COVEN_SETUP_ARGS_PATH", &args_path)
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&stdout_path)?)
        .stderr(fs::File::create(&stderr_path)?)
        .spawn_serialized()?;
    child
        .stdin
        .as_mut()
        .context("helper stdin")?
        .write_all(b"terminal-input\n")?;
    drop(child.stdin.take());
    let status = child.wait()?;
    assert!(
        status.success(),
        "helper failed with {status}\nstdout:\n{}\nstderr:\n{}",
        fs::read_to_string(&stdout_path).unwrap_or_default(),
        fs::read_to_string(&stderr_path).unwrap_or_default(),
    );

    assert_eq!(fs::read_to_string(args_path)?, "login\n");
    assert!(
        fs::read_to_string(stdout_path)?.contains("copilot-stdout:terminal-input"),
        "Copilot stdout should remain attached to the inherited terminal"
    );
    assert!(
        fs::read_to_string(stderr_path)?.contains("copilot-stderr:terminal-input"),
        "Copilot stderr should remain attached to the inherited terminal"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn copilot_inherited_terminal_helper() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_COPILOT_HELPER").is_none() {
        return Ok(());
    }
    let executable =
        PathBuf::from(std::env::var_os("COVEN_SETUP_COPILOT_PATH").context("Copilot path")?);
    let provider = copilot::descriptor();
    let providers = [provider];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: executable,
        version: Some("1.2.3".to_owned()),
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Copilot), &providers, &mut runtime)?;

    assert!(summary.completed());
    Ok(())
}

#[test]
fn every_provider_inherits_hostile_streams_without_report_leakage() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_MATRIX_HELPER").is_some() {
        return Ok(());
    }
    let temp = test_tempdir()?;
    let executable = compile_setup_provider_probe(temp.path())?;

    for provider in [ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot] {
        let args_path = temp.path().join(format!("{}-args.txt", provider.as_str()));
        let report_path = temp
            .path()
            .join(format!("{}-report.json", provider.as_str()));
        let private_path = temp.path().join(format!("{}-private", provider.as_str()));
        let input = format!("terminal-input-{}", provider.as_str());
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "provider_matrix_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("COVEN_SETUP_MATRIX_HELPER", "1")
            .env("COVEN_SETUP_MATRIX_PROVIDER", provider.as_str())
            .env("COVEN_SETUP_MATRIX_ACTION", "verify")
            .env("COVEN_SETUP_MATRIX_EXECUTABLE", &executable)
            .env("COVEN_SETUP_MATRIX_REPORT", &report_path)
            .env("COVEN_SETUP_PROBE_MODE", "streams")
            .env("COVEN_SETUP_PROBE_ARGS", &args_path)
            .env("COVEN_SETUP_PROBE_PRIVATE", &private_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_serialized()?;
        child
            .stdin
            .as_mut()
            .context("matrix helper stdin")?
            .write_all(format!("{input}\n").as_bytes())?;
        drop(child.stdin.take());
        let output = child.wait_with_output()?;

        assert!(
            output.status.success(),
            "{} stream helper failed\nstdout:\n{}\nstderr:\n{}",
            provider.as_str(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains(&format!("provider-stdout:{input}")));
        assert!(stderr.contains("provider-stderr:\u{1b}[31m"));
        assert!(stdout.contains(&format!("{}: completed", provider_label(provider))));
        assert_eq!(
            fs::read_to_string(&args_path)?,
            expected_verification_args(provider)
        );

        let report_text = fs::read_to_string(&report_path)?;
        let report: serde_json::Value = serde_json::from_str(&report_text)?;
        assert_eq!(report["harness"], provider.as_str());
        assert_eq!(report["cli_version"], "1.2.3");
        assert_eq!(report["completed"], true);
        for forbidden in [
            "provider-stdout",
            "provider-stderr",
            "oauth",
            "account",
            "token",
            "model",
            "bearer",
            "authorization",
            "cookie",
            "\u{1b}",
            &input,
            &private_path.to_string_lossy(),
        ] {
            assert!(
                !report_text.contains(forbidden),
                "{} report leaked {forbidden:?}: {report_text}",
                provider.as_str()
            );
        }
    }
    Ok(())
}

#[test]
fn every_provider_login_and_verify_timeout_reaps_descendants() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_MATRIX_HELPER").is_some() {
        return Ok(());
    }
    let temp = test_tempdir()?;
    let executable = compile_setup_provider_probe(temp.path())?;
    let warmup = Command::new(&executable)
        .arg("--version")
        .output_serialized()?;
    anyhow::ensure!(
        warmup.status.success(),
        "setup provider probe warmup failed:\n{}",
        String::from_utf8_lossy(&warmup.stderr)
    );

    for provider in [ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot] {
        for action in ["login", "verify"] {
            let state_path = temp
                .path()
                .join(format!("{}-{action}-state.txt", provider.as_str()));
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "provider_matrix_helper",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("COVEN_SETUP_MATRIX_HELPER", "1")
                .env("COVEN_SETUP_MATRIX_PROVIDER", provider.as_str())
                .env("COVEN_SETUP_MATRIX_ACTION", action)
                .env("COVEN_SETUP_MATRIX_EXECUTABLE", &executable)
                .env("COVEN_SETUP_PROBE_MODE", "timeout")
                .env("COVEN_SETUP_PROBE_STATE", &state_path)
                .stdin(Stdio::null())
                .output_serialized()?;
            assert!(
                output.status.success(),
                "{} {action} timeout helper failed\nstdout:\n{}\nstderr:\n{}",
                provider.as_str(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains(&format!("{}: timed_out", provider_label(provider))),
                "{} {action} did not report the injected timeout\nstdout:\n{}\nstderr:\n{}",
                provider.as_str(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            let state = fs::read_to_string(&state_path).with_context(|| {
                format!(
                    "read {} {action} timeout state\nstdout:\n{}\nstderr:\n{}",
                    provider.as_str(),
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                )
            })?;
            let mut lines = state.lines();
            let current_dir = PathBuf::from(lines.next().context("probe current directory")?);
            let coven_home = PathBuf::from(lines.next().unwrap_or_default());
            let parent_pid = lines.next().context("probe parent pid")?.parse::<u32>()?;
            let child_pid = lines
                .next()
                .context("probe descendant pid")?
                .parse::<u32>()?;
            wait_for_process_stop(parent_pid, "timed-out provider parent")?;
            wait_for_process_stop(child_pid, "timed-out provider descendant")?;
            if action == "verify" {
                assert!(
                    !current_dir.exists(),
                    "verification cwd survived timeout: {current_dir:?}"
                );
                assert!(
                    !coven_home.exists(),
                    "verification COVEN_HOME survived timeout: {coven_home:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn provider_matrix_helper() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_MATRIX_HELPER").is_none() {
        return Ok(());
    }
    let provider =
        parse_provider(&std::env::var("COVEN_SETUP_MATRIX_PROVIDER").context("matrix provider")?)?;
    let action = std::env::var("COVEN_SETUP_MATRIX_ACTION").context("matrix action")?;
    let executable = PathBuf::from(
        std::env::var_os("COVEN_SETUP_MATRIX_EXECUTABLE").context("matrix executable")?,
    );
    let descriptor = match provider {
        ProviderId::Codex => codex::descriptor(),
        ProviderId::Claude => claude::descriptor(),
        ProviderId::Copilot => copilot::descriptor(),
    };
    let providers = [descriptor];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: executable,
        version: None,
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(provider_selector(provider));
    setup_options.mode = match action.as_str() {
        "login" => SetupMode::Login,
        "verify" => SetupMode::VerifyOnly,
        other => anyhow::bail!("unsupported matrix action {other}"),
    };
    setup_options.timeout = if std::env::var("COVEN_SETUP_PROBE_MODE").as_deref() == Ok("timeout") {
        Duration::from_secs(1)
    } else {
        POSITIVE_PROCESS_HANG_GUARD
    };
    setup_options.report_json = std::env::var_os("COVEN_SETUP_MATRIX_REPORT").map(PathBuf::from);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    render_human(&summary, &mut io::stdout().lock())?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn verify_ephemeral_state_reaches_provider_then_is_removed() -> Result<()> {
    let temp = test_tempdir()?;
    let fake_codex = temp.path().join("codex");
    let observation_path = temp.path().join("verification-state.txt");
    let version_observation_path = temp.path().join("version-state.txt");
    let args_path = temp.path().join("verification-args");
    let report_path = temp.path().join("verification-report.json");
    let stdout_path = temp.path().join("verification.stdout");
    let stderr_path = temp.path().join("verification.stderr");
    install_report_provider(
        &fake_codex,
        "Authenticated alice123 account 123.456.789 sk-proj-123 version 1.2.3",
    )?;

    let status = Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "verify_ephemeral_state_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("COVEN_SETUP_VERIFY_HELPER", "1")
        .env("COVEN_SETUP_VERIFY_EXECUTABLE", &fake_codex)
        .env("COVEN_SETUP_REPORT_PATH", &report_path)
        .stdin(Stdio::null())
        .stdout(fs::File::create(&stdout_path)?)
        .stderr(fs::File::create(&stderr_path)?)
        .status_serialized()?;
    assert!(
        status.success(),
        "verification helper failed with {status}\nstdout:\n{}\nstderr:\n{}",
        fs::read_to_string(&stdout_path).unwrap_or_default(),
        fs::read_to_string(&stderr_path).unwrap_or_default(),
    );

    let observation = fs::read_to_string(&observation_path)?;
    let mut lines = observation.lines();
    let current_dir = PathBuf::from(lines.next().context("recorded working directory")?);
    let coven_home = PathBuf::from(lines.next().context("recorded COVEN_HOME")?);
    let expected_coven_home = current_dir.join("coven-home");
    let expected_coven_home = expected_coven_home.to_string_lossy();
    assert_eq!(
        coven_home.to_string_lossy(),
        expected_coven_home
            .strip_prefix("/private")
            .unwrap_or(&expected_coven_home),
    );
    assert!(
        !current_dir.exists(),
        "ephemeral verification state should be removed: {current_dir:?}"
    );
    assert_eq!(
        fs::read_to_string(version_observation_path)?,
        observation,
        "version probing must use the same ephemeral cwd and COVEN_HOME"
    );
    assert_eq!(
        fs::read_to_string(args_path)?,
        concat!(
            "exec\n",
            "--skip-git-repo-check\n",
            "--color\n",
            "never\n",
            "--\n",
            "Reply with OK.\n"
        )
    );

    let stdout = fs::read_to_string(stdout_path)?;
    let stderr = fs::read_to_string(stderr_path)?;
    assert!(stdout.contains("provider-stdout:oauth token private-path="));
    assert!(stderr.contains("provider-stderr:account model bearer="));
    let report = fs::read_to_string(report_path)?;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&report)?["cli_version"],
        "1.2.3"
    );
    for forbidden in [
        "provider-stdout",
        "provider-stderr",
        "oauth",
        "account",
        "token",
        "model",
        "bearer",
        &observation_path.to_string_lossy(),
        &current_dir.to_string_lossy(),
    ] {
        assert!(
            !report.contains(forbidden),
            "verification report leaked {forbidden:?}: {report}"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn version_probe_reaps_detached_provider_descendants() -> Result<()> {
    let temp = test_tempdir()?;
    let fake_codex = temp.path().join("codex");
    let pid_path = temp.path().join("version-descendant.pid");
    let report_path = temp.path().join("report.json");
    install_report_provider(&fake_codex, "1.2.3")?;
    // The empty pid file requests a child that outlives the version probe.
    fs::write(&pid_path, "")?;
    let providers = [codex::descriptor()];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: fake_codex,
        version: None,
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(report_path);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert!(summary.completed());
    let pid = fs::read_to_string(pid_path)?
        .parse::<u32>()
        .context("version descendant pid")?;
    wait_for_process_exit(pid)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn canonical_provider_launchers_produce_reports_with_trusted_provider_versions() -> Result<()> {
    use std::os::unix::fs::symlink;

    for (provider, canonical_name, banner, expected_version) in [
        (
            copilot::descriptor(),
            "npm-loader.js",
            "GitHub Copilot CLI 1.0.107.\nRun 'copilot update' to check for updates.",
            "1.0.107",
        ),
        (
            codex::descriptor(),
            "launcher.js",
            "OpenAI Codex v0.167.0",
            "v0.167.0",
        ),
        (
            claude::descriptor(),
            "2.1.322",
            "2.1.322 (Claude Code)",
            "2.1.322",
        ),
    ] {
        let temp = test_tempdir()?;
        let bin = temp.path().join("bin");
        let package = temp.path().join("package");
        fs::create_dir_all(&bin)?;
        fs::create_dir_all(&package)?;
        let executable = package.join(canonical_name);
        install_report_provider(&executable, banner)?;
        symlink(&executable, bin.join(&provider.executable))?;
        let discovery =
            SystemExecutableDiscovery::from_path(Some(std::env::join_paths([bin])?), None);
        assert_eq!(
            discovery
                .discover(&provider)?
                .context("provider discovered")?
                .path,
            fs::canonicalize(&executable)?,
            "version recognition must retain canonical executable discovery"
        );
        let id = provider.id;
        let providers = [provider];
        let terminal = FixedTerminal(true);
        let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
        let clock = SystemClock::new();
        let mut launcher = SystemProcessLauncher;
        let report_path = temp.path().join("report.json");
        let mut setup_options = options(provider_selector(id));
        setup_options.mode = SetupMode::VerifyOnly;
        setup_options.report_json = Some(report_path.clone());
        let mut runtime = SetupRuntime {
            discovery: &discovery,
            confirmer: &mut confirmer,
            terminal: &terminal,
            clock: &clock,
            launcher: &mut launcher,
        };

        let summary = run_setup(&setup_options, &providers, &mut runtime)
            .with_context(|| format!("report for {} via {canonical_name}", id.as_str()))?;

        assert!(summary.completed());
        let report: serde_json::Value = serde_json::from_slice(&fs::read(report_path)?)?;
        assert_eq!(report["cli_version"], expected_version);
        assert_eq!(report["harness"], id.as_str());
        assert_eq!(report["candidate_commit"], setup_options.candidate_commit);
        assert_eq!(report["completed"], true);
        assert_eq!(report.as_object().context("report object")?.len(), 7);
        assert_eq!(
            fs::read_to_string(package.join("verification-args"))?,
            format!("{}\n", expected_verification_args(id))
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn version_probe_rejects_contextual_account_identifier() -> Result<()> {
    let temp = test_tempdir()?;
    let fake_codex = temp.path().join("codex");
    let report_path = temp.path().join("report.json");
    let version_marker = temp.path().join("version-ran");
    install_report_provider(&fake_codex, "Authenticated account 123.456.789")?;
    let providers = [codex::descriptor()];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: fake_codex,
        version: None,
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(report_path.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let error = run_setup(&setup_options, &providers, &mut runtime)
        .expect_err("contextual account identifier must not become a CLI version");

    assert!(matches!(error, SetupError::Rejected));
    assert!(!report_path.exists());
    assert_eq!(
        fs::read_to_string(version_marker)?,
        "probed\n",
        "privacy refusal must exercise the hostile version output, not an earlier timeout"
    );
    assert!(
        !temp.path().join("verification-args").exists(),
        "unusable report metadata must be refused before a potentially billable turn"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn verification_fails_when_ephemeral_state_cannot_be_removed() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let provider = codex::descriptor();
    let providers = [provider];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let blocked_root = Rc::new(RefCell::new(None));
    let mut launcher = CleanupBlockingLauncher {
        blocked_root: Rc::clone(&blocked_root),
    };
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert_eq!(summary.results[0].outcome, Outcome::VerificationFailed);
    let root = blocked_root
        .borrow()
        .clone()
        .context("verification working directory")?;
    let mut permissions = fs::metadata(&root)?.permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&root, permissions)?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn verify_ephemeral_state_helper() -> Result<()> {
    if std::env::var_os("COVEN_SETUP_VERIFY_HELPER").is_none() {
        return Ok(());
    }
    let executable = PathBuf::from(
        std::env::var_os("COVEN_SETUP_VERIFY_EXECUTABLE").context("verification executable")?,
    );
    let report_path =
        PathBuf::from(std::env::var_os("COVEN_SETUP_REPORT_PATH").context("report path")?);
    let providers = [codex::descriptor()];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: executable,
        version: None,
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(report_path);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert!(summary.completed());
    Ok(())
}

#[cfg(unix)]
#[test]
fn declining_setup_does_not_execute_provider_version_command() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_tempdir()?;
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin)?;
    let marker = temp.path().join("version-ran");
    let executable = bin.join("fake-codex");
    write_script(
        &executable,
        format!(
            "#!/bin/sh\nprintf ran > '{}'\nprintf 'fake-codex 1.2.3\\n'\n",
            marker.display()
        ),
    )?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;

    let provider = descriptor(ProviderId::Codex);
    let providers = [provider];
    let discovery = SystemExecutableDiscovery::from_path(Some(std::env::join_paths([bin])?), None);
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Declined]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;

    assert_eq!(summary.results[0].outcome, Outcome::Declined);
    assert!(
        !marker.exists(),
        "provider code ran before explicit setup consent"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn completed_verification_reaps_detached_provider_descendants() -> Result<()> {
    let temp = test_tempdir()?;
    let pid_file = temp.path().join("descendant.pid");
    let provider = ProviderDescriptor::new(
        ProviderId::Codex,
        "sh",
        "Install the shell from its official source.",
    )
    .with_verification(CommandSpec::new([
        "-c",
        "sleep 30 >/dev/null 2>&1 & printf '%s' \"$!\" > \"$1\"",
        "setup-completed",
        pid_file.to_str().context("test path must be valid UTF-8")?,
    ]));
    let providers = [provider];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: PathBuf::from("/bin/sh"),
        version: None,
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = SystemClock::new();
    let mut launcher = SystemProcessLauncher;
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    assert!(summary.completed());
    let pid = fs::read_to_string(pid_file)?
        .parse::<u32>()
        .context("descendant pid")?;
    wait_for_process_exit(pid)?;
    Ok(())
}

#[test]
fn failed_verification_cannot_publish_a_preflight_version_report() -> Result<()> {
    let temp = test_tempdir()?;
    let report_path = temp.path().join("report.json");
    let providers = [descriptor(ProviderId::Copilot)];
    let discovery = FakeDiscovery::all_present(&providers, "1.0.107");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(17)]);
    let mut setup_options = options(Selector::Copilot);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(report_path.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let error = run_setup(&setup_options, &providers, &mut runtime)
        .expect_err("a version preflight cannot certify a failed verification turn");

    assert_eq!(error, SetupError::Incomplete(Outcome::VerificationFailed));
    assert_eq!(
        error.to_string(),
        "setup did not complete (verification_failed). No report was written."
    );
    assert_eq!(launcher.launches.len(), 1);
    assert!(!report_path.exists());
    assert_eq!(fs::read_dir(temp.path())?.count(), 0);
    Ok(())
}

#[test]
fn report_publication_is_fail_if_exists_atomic_and_redaction_closed() -> Result<()> {
    let temp = test_tempdir()?;
    let existing = temp.path().join("existing.json");
    fs::write(&existing, b"keep-me")?;
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider.clone()];
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = SetupMode::VerifyOnly;
    setup_options.report_json = Some(existing.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let error = run_setup(&setup_options, &providers, &mut runtime)
        .expect_err("an existing report must be refused");
    assert!(matches!(error, SetupError::Exists));
    assert_eq!(fs::read(&existing)?, b"keep-me");
    assert!(confirmer.requests.is_empty());
    assert!(launcher.launches.is_empty());

    let rejected = temp.path().join("rejected.json");
    let rejected_version = format!(
        "oauth account token model \u{1b}[31m {}",
        temp.path().join("private").display()
    );
    let discovery = FakeDiscovery::all_present(&providers, &rejected_version);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    setup_options.report_json = Some(rejected.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let error = run_setup(&setup_options, &providers, &mut runtime)
        .expect_err("unsafe report data must fail closed");
    assert!(matches!(error, SetupError::Rejected));
    assert!(!rejected.exists());
    assert!(
        launcher.launches.is_empty(),
        "unsafe cached metadata must be refused before a potentially billable turn"
    );

    let unresolved = temp.path().join("unresolved.json");
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: PathBuf::from("fake-codex"),
        version: None,
    }));
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    setup_options.report_json = Some(unresolved.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let error = run_setup(&setup_options, &providers, &mut runtime)
        .expect_err("certification requires a resolved CLI version");
    assert!(matches!(error, SetupError::Rejected));
    assert!(!unresolved.exists());
    assert!(
        launcher.launches.is_empty(),
        "unresolved metadata must be refused before a potentially billable turn"
    );

    let published = temp.path().join("published.json");
    let discovery = FakeDiscovery::all_present(&providers, "1.2.3");
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let mut launcher = FakeLauncher::new([LaunchBehavior::exit(0)]);
    setup_options.report_json = Some(published.clone());
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = run_setup(&setup_options, &providers, &mut runtime)?;
    assert!(summary.completed());
    let parsed: serde_json::Value = serde_json::from_slice(&fs::read(&published)?)?;
    assert_eq!(parsed["cli_version"], "1.2.3");
    let mut result_fields = parsed
        .as_object()
        .context("flat report result object")?
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    result_fields.sort_unstable();
    assert_eq!(
        result_fields,
        [
            "candidate_commit",
            "cli_version",
            "completed",
            "duration",
            "exit_class",
            "harness",
            "platform",
        ]
    );
    let entries = fs::read_dir(temp.path())?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert!(
        entries
            .iter()
            .all(|name| !name.to_string_lossy().contains(".tmp")),
        "atomic report staging file was left behind: {entries:?}"
    );
    Ok(())
}

#[test]
fn executable_discovery_is_injectable_and_rejects_non_executables() -> Result<()> {
    let temp = test_tempdir()?;
    let bin = temp.path().join("bin");
    fs::create_dir_all(&bin)?;
    let executable = bin.join(if cfg!(windows) {
        "fake-cli.exe"
    } else {
        "fake-cli"
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        write_script(&executable, b"#!/bin/sh\nprintf 'fake-cli 1.2.3\\n'\n")?;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    }
    #[cfg(not(unix))]
    fs::write(&executable, b"fixture")?;
    #[cfg(windows)]
    fs::write(bin.join("fake-cli"), b"npm shell shim")?;
    let path = std::env::join_paths([&bin])?;
    let discovery = SystemExecutableDiscovery::from_path(Some(path), Some(OsString::from(".EXE")));
    let _environment_discovery = SystemExecutableDiscovery::from_environment();
    let _system_confirmer = setup::SystemConfirmer;
    let _system_terminal = setup::SystemTerminalState;
    let provider =
        ProviderDescriptor::new(ProviderId::Codex, "fake-cli", "Official install guidance.");
    let resolved = discovery
        .discover(&provider)?
        .context("executable should be discovered")?;
    #[cfg(windows)]
    assert!(resolved
        .path
        .to_string_lossy()
        .eq_ignore_ascii_case(&fs::canonicalize(&executable)?.to_string_lossy()));
    #[cfg(not(windows))]
    assert_eq!(resolved.path, fs::canonicalize(&executable)?);
    assert_eq!(resolved.version, None);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&resolved.path, fs::Permissions::from_mode(0o644))?;
        assert!(discovery.discover(&provider)?.is_none());
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn executable_discovery_normalizes_explicit_relative_paths() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let temp = test_tempdir()?;
    let executable = temp.path().join("relative-cli");
    write_script(&executable, b"#!/bin/sh\nprintf 'relative-cli 1.2.3\\n'\n")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;
    let relative = executable.strip_prefix(std::env::current_dir()?)?;
    let provider = ProviderDescriptor::new(
        ProviderId::Codex,
        relative.to_string_lossy(),
        "Official install guidance.",
    );
    let discovery = SystemExecutableDiscovery::from_path(None, None);

    let resolved = discovery
        .discover(&provider)?
        .context("relative executable should be discovered")?;

    assert!(resolved.path.is_absolute(), "{:?}", resolved.path);
    assert_eq!(resolved.path, fs::canonicalize(executable)?);
    Ok(())
}

#[test]
fn human_summary_never_echoes_paths_launch_errors_or_terminal_bytes() -> Result<()> {
    let temp = test_tempdir()?;
    let private_path = temp.path().join("private");
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider];
    let discovery = FixedDiscovery(Some(ResolvedExecutable {
        path: private_path.join("oauth-token"),
        version: Some("1.2.3".to_owned()),
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([ConsentDecision::Accepted]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([LaunchBehavior::Error(format!(
        "account token model \u{1b}[31m {}",
        private_path.display()
    ))]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;
    let mut rendered = Vec::new();
    render_human(&summary, &mut rendered)?;
    let rendered = String::from_utf8(rendered)?;
    assert_eq!(rendered, "Codex: provider_failed\n");
    let mut guidance = Vec::new();
    setup::render_recovery(&summary, &mut guidance)?;
    let guidance = String::from_utf8(guidance)?;
    assert!(guidance.contains("coven doctor"));
    assert!(!guidance.contains("token"));
    assert!(!guidance.contains('\x1b'));
    assert!(!guidance.contains(&private_path.to_string_lossy().into_owned()));
    let debug = format!("{summary:?}");
    assert!(!debug.contains("oauth-token"), "{debug}");
    assert!(
        !debug.contains(&private_path.to_string_lossy().into_owned()),
        "{debug}"
    );
    Ok(())
}

fn run_provider_matrix_case(
    provider: ProviderId,
    mode: SetupMode,
    interactive: bool,
    present: bool,
    consent: ConsentDecision,
    behavior: LaunchBehavior,
    timeout: Duration,
) -> Result<(Outcome, usize)> {
    let descriptor = match provider {
        ProviderId::Codex => codex::descriptor(),
        ProviderId::Claude => claude::descriptor(),
        ProviderId::Copilot => copilot::descriptor(),
    };
    let providers = [descriptor];
    let discovery = FixedDiscovery(present.then(|| ResolvedExecutable {
        path: PathBuf::from(format!("fake-{}", provider.as_str())),
        version: None,
    }));
    let terminal = FixedTerminal(interactive);
    let mut confirmer = FakeConfirmer::new([consent]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([behavior]);
    let mut setup_options = options(match provider {
        ProviderId::Codex => Selector::Codex,
        ProviderId::Claude => Selector::Claude,
        ProviderId::Copilot => Selector::Copilot,
    });
    setup_options.mode = mode;
    setup_options.timeout = timeout;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };

    let summary = run_setup(&setup_options, &providers, &mut runtime)?;

    let mut guidance = Vec::new();
    setup::render_recovery(&summary, &mut guidance)?;
    let hint = String::from_utf8(guidance)?;
    match summary.results[0].outcome {
        Outcome::Completed | Outcome::NotInstalled => assert!(hint.is_empty()),
        Outcome::NonTty => assert!(hint.contains("interactive terminal")),
        Outcome::TimedOut => assert!(hint.contains("timed out")),
        Outcome::VerificationFailed => assert!(hint.contains("may incur charges")),
        Outcome::Cancelled | Outcome::Declined | Outcome::ProviderFailed => {
            assert!(hint.contains(&format!("coven setup {}", provider.as_str())));
        }
    }
    assert!(!hint.contains("--verify"));
    assert!(!hint.contains("fake-"));

    Ok((summary.results[0].outcome, launcher.launches.len()))
}

fn run_single(
    mode: SetupMode,
    version: Option<&str>,
    consent: ConsentDecision,
    behavior: LaunchBehavior,
) -> Result<Outcome> {
    let provider = descriptor(ProviderId::Codex);
    let providers = [provider];
    let discovery = FixedDiscovery(version.map(|version| ResolvedExecutable {
        path: PathBuf::from("fake-codex"),
        version: Some(version.to_owned()),
    }));
    let terminal = FixedTerminal(true);
    let mut confirmer = FakeConfirmer::new([consent]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([behavior]);
    let mut setup_options = options(Selector::Codex);
    setup_options.mode = mode;
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    Ok(run_setup(&setup_options, &providers, &mut runtime)?.results[0].outcome)
}

fn run_codex(
    terminal: FixedTerminal,
    version: Option<&str>,
    consent: ConsentDecision,
    behavior: LaunchBehavior,
) -> Result<(Outcome, usize, String)> {
    let provider = codex::descriptor();
    let providers = [provider];
    let discovery = FixedDiscovery(version.map(|version| ResolvedExecutable {
        path: PathBuf::from("fake-codex"),
        version: Some(version.to_owned()),
    }));
    let mut confirmer = FakeConfirmer::new([consent]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([behavior]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = run_setup(&options(Selector::Codex), &providers, &mut runtime)?;
    let mut rendered = Vec::new();
    render_human(&summary, &mut rendered)?;
    Ok((
        summary.results[0].outcome,
        launcher.launches.len(),
        String::from_utf8(rendered)?,
    ))
}

fn run_claude(
    terminal: FixedTerminal,
    version: Option<&str>,
    consent: ConsentDecision,
    behavior: LaunchBehavior,
) -> Result<(Outcome, usize, String)> {
    let provider = claude::descriptor();
    let providers = [provider];
    let discovery = FixedDiscovery(version.map(|version| ResolvedExecutable {
        path: PathBuf::from("fake-claude"),
        version: Some(version.to_owned()),
    }));
    let mut confirmer = FakeConfirmer::new([consent]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([behavior]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = run_setup(&options(Selector::Claude), &providers, &mut runtime)?;
    let mut rendered = Vec::new();
    render_human(&summary, &mut rendered)?;
    Ok((
        summary.results[0].outcome,
        launcher.launches.len(),
        String::from_utf8(rendered)?,
    ))
}

fn run_copilot(
    terminal: FixedTerminal,
    version: Option<&str>,
    consent: ConsentDecision,
    behavior: LaunchBehavior,
) -> Result<(Outcome, usize, String)> {
    let provider = copilot::descriptor();
    let providers = [provider];
    let discovery = FixedDiscovery(version.map(|version| ResolvedExecutable {
        path: PathBuf::from("fake-copilot"),
        version: Some(version.to_owned()),
    }));
    let mut confirmer = FakeConfirmer::new([consent]);
    let clock = FakeClock::default();
    let mut launcher = FakeLauncher::new([behavior]);
    let mut runtime = SetupRuntime {
        discovery: &discovery,
        confirmer: &mut confirmer,
        terminal: &terminal,
        clock: &clock,
        launcher: &mut launcher,
    };
    let summary = run_setup(&options(Selector::Copilot), &providers, &mut runtime)?;
    let mut rendered = Vec::new();
    render_human(&summary, &mut rendered)?;
    Ok((
        summary.results[0].outcome,
        launcher.launches.len(),
        String::from_utf8(rendered)?,
    ))
}

struct FixedTerminal(bool);

impl TerminalState for FixedTerminal {
    fn is_interactive(&self) -> bool {
        self.0
    }
}

struct FixedDiscovery(Option<ResolvedExecutable>);

impl ExecutableDiscovery for FixedDiscovery {
    fn discover(&self, _provider: &ProviderDescriptor) -> io::Result<Option<ResolvedExecutable>> {
        Ok(self.0.clone())
    }
}

struct FakeDiscovery {
    entries: Vec<(ProviderId, Option<ResolvedExecutable>)>,
    calls: RefCell<Vec<ProviderId>>,
}

impl FakeDiscovery {
    fn all_present(providers: &[ProviderDescriptor], version: &str) -> Self {
        Self {
            entries: providers
                .iter()
                .map(|provider| {
                    (
                        provider.id,
                        Some(ResolvedExecutable {
                            path: PathBuf::from(format!("/fixture/{}", provider.executable)),
                            version: Some(version.to_owned()),
                        }),
                    )
                })
                .collect(),
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl ExecutableDiscovery for FakeDiscovery {
    fn discover(&self, provider: &ProviderDescriptor) -> io::Result<Option<ResolvedExecutable>> {
        self.calls.borrow_mut().push(provider.id);
        Ok(self
            .entries
            .iter()
            .find(|(id, _)| *id == provider.id)
            .and_then(|(_, executable)| executable.clone()))
    }
}

struct FakeConfirmer {
    decisions: VecDeque<ConsentDecision>,
    requests: Vec<ConsentRequest>,
}

impl FakeConfirmer {
    fn new(decisions: impl IntoIterator<Item = ConsentDecision>) -> Self {
        Self {
            decisions: decisions.into_iter().collect(),
            requests: Vec::new(),
        }
    }
}

impl Confirmer for FakeConfirmer {
    fn confirm(&mut self, request: &ConsentRequest) -> io::Result<ConsentDecision> {
        self.requests.push(request.clone());
        Ok(self
            .decisions
            .pop_front()
            .unwrap_or(ConsentDecision::Cancelled))
    }
}

#[derive(Default)]
struct FakeClock {
    now: Cell<Duration>,
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get().saturating_add(duration));
    }
}

enum LaunchBehavior {
    Exit {
        polls_before_exit: usize,
        exit: ProcessExit,
        terminated: Rc<Cell<bool>>,
    },
    Error(String),
}

impl LaunchBehavior {
    fn exit(code: i32) -> Self {
        Self::Exit {
            polls_before_exit: 0,
            exit: ProcessExit::Exited(code),
            terminated: Rc::new(Cell::new(false)),
        }
    }

    fn signalled() -> Self {
        Self::Exit {
            polls_before_exit: 0,
            exit: ProcessExit::Signalled,
            terminated: Rc::new(Cell::new(false)),
        }
    }

    fn never(terminated: Rc<Cell<bool>>) -> Self {
        Self::Exit {
            polls_before_exit: usize::MAX,
            exit: ProcessExit::Signalled,
            terminated,
        }
    }
}

struct FakeLauncher {
    behaviors: VecDeque<LaunchBehavior>,
    launches: Vec<LaunchRequest>,
}

impl FakeLauncher {
    fn new(behaviors: impl IntoIterator<Item = LaunchBehavior>) -> Self {
        Self {
            behaviors: behaviors.into_iter().collect(),
            launches: Vec::new(),
        }
    }
}

#[cfg(unix)]
struct CleanupBlockingLauncher {
    blocked_root: Rc<RefCell<Option<PathBuf>>>,
}

#[cfg(unix)]
impl ProcessLauncher for CleanupBlockingLauncher {
    fn launch(&mut self, request: &LaunchRequest) -> io::Result<Box<dyn RunningProcess>> {
        use std::os::unix::fs::PermissionsExt;

        let root = request
            .current_dir
            .clone()
            .ok_or_else(|| io::Error::other("verification working directory was not set"))?;
        let mut permissions = fs::metadata(&root)?.permissions();
        permissions.set_mode(0o500);
        fs::set_permissions(&root, permissions)?;
        self.blocked_root.replace(Some(root));
        Ok(Box::new(FakeProcess {
            polls_before_exit: 0,
            exit: ProcessExit::Exited(0),
            terminated: Rc::new(Cell::new(false)),
        }))
    }
}

impl ProcessLauncher for FakeLauncher {
    fn launch(&mut self, request: &LaunchRequest) -> io::Result<Box<dyn RunningProcess>> {
        self.launches.push(request.clone());
        match self
            .behaviors
            .pop_front()
            .unwrap_or_else(|| LaunchBehavior::exit(0))
        {
            LaunchBehavior::Exit {
                polls_before_exit,
                exit,
                terminated,
            } => Ok(Box::new(FakeProcess {
                polls_before_exit,
                exit,
                terminated,
            })),
            LaunchBehavior::Error(message) => Err(io::Error::other(message)),
        }
    }
}

struct FakeProcess {
    polls_before_exit: usize,
    exit: ProcessExit,
    terminated: Rc<Cell<bool>>,
}

impl RunningProcess for FakeProcess {
    fn try_wait(&mut self) -> io::Result<Option<ProcessExit>> {
        if self.polls_before_exit == 0 {
            Ok(Some(self.exit))
        } else {
            self.polls_before_exit = self.polls_before_exit.saturating_sub(1);
            Ok(None)
        }
    }

    fn terminate_tree(&mut self) -> io::Result<()> {
        self.terminated.set(true);
        Ok(())
    }

    fn wait(&mut self) -> io::Result<ProcessExit> {
        Ok(self.exit)
    }
}

#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(unix)]
fn wait_for_process_exit(pid: u32) -> Result<()> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while process_is_alive(pid) {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "timed out waiting for descendant {pid} to exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Waits until the PTY transcript contains `needle`. The deadline is only a
/// hang guard: a provider stopped by job control never prints again, so the
/// failure shows the transcript instead of wedging the suite.
#[cfg(unix)]
fn wait_for_transcript(
    transcript: &std::sync::Arc<std::sync::Mutex<String>>,
    needle: &str,
    deadline: Instant,
) -> Result<()> {
    loop {
        if transcript.lock().expect("transcript lock").contains(needle) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "timed out waiting for {needle:?}; transcript so far:\n{}",
                transcript.lock().expect("transcript lock")
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Regression for #1370. A provider login runs in its own process group so a
/// timeout can stop everything it started; without also owning the terminal's
/// foreground, that group is stopped by SIGTTOU as soon as the login changes
/// terminal modes, and `coven setup` hangs after consent. This drives the real
/// binary through a real PTY with a fake provider that does what an
/// interactive login does: change modes, then read a line. `--verify` then
/// makes Coven itself read a second consent, which only works once it has
/// taken the terminal back.
#[cfg(unix)]
#[test]
fn login_owns_the_terminal_so_an_interactive_provider_can_change_modes_and_read() -> Result<()> {
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::{Arc, Mutex};

    for (selector, executable) in [
        ("claude", "claude"),
        ("codex", "codex"),
        ("copilot", "copilot"),
    ] {
        let temp = test_tempdir()?;
        let bin = temp.path().join("bin");
        fs::create_dir_all(&bin)?;
        let fake = bin.join(executable);
        write_script(
            &fake,
            "#!/bin/sh\n\
             case \"$1\" in --version|-v|version) echo \"9.9.9\"; exit 0;; esac\n\
             case \"$*\" in *'Reply with OK.'*) echo OK; exit 0;; esac\n\
             echo \"fake login: started\"\n\
             stty -echo\n\
             echo \"fake login: modes changed\"\n\
             read answer\n\
             stty echo\n\
             echo \"fake login: read '$answer'\"\n",
        )?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;

        let mut command = CommandBuilder::new(coven_bin());
        command.args(["setup", selector, "--verify"]);
        command.cwd(temp.path());
        command.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        command.env("COVEN_HOME", temp.path().join("coven-home"));
        command.env("HOME", temp.path());
        command.env("TERM", "xterm-256color");
        // The pair is open before it is close-on-exec, so opening it and
        // spawning into it share the lock every other launch here takes.
        let (pair, mut child) = setup::process::launch_serialized(|| -> Result<_> {
            let pair = native_pty_system().openpty(PtySize {
                rows: 24,
                cols: 160,
                pixel_width: 0,
                pixel_height: 0,
            })?;
            let child = pair.slave.spawn_command(command)?;
            Ok((pair, child))
        })?;
        drop(pair.slave);

        let transcript = Arc::new(Mutex::new(String::new()));
        let mut reader = pair.master.try_clone_reader()?;
        let sink = Arc::clone(&transcript);
        let reader_thread = std::thread::spawn(move || {
            let mut buffer = [0_u8; 1024];
            while let Ok(read) = reader.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                sink.lock()
                    .expect("transcript lock")
                    .push_str(&String::from_utf8_lossy(&buffer[..read]));
            }
        });
        let mut writer = pair.master.take_writer()?;
        let deadline = Instant::now() + Duration::from_secs(30);

        wait_for_transcript(&transcript, "Continue? [y/N]", deadline)
            .with_context(|| format!("{selector}: consent prompt"))?;
        writer.write_all(b"y\n")?;
        writer.flush()?;
        wait_for_transcript(&transcript, "fake login: modes changed", deadline).with_context(
            || format!("{selector}: the provider must be able to change terminal modes"),
        )?;
        writer.write_all(b"hello\n")?;
        writer.flush()?;
        wait_for_transcript(&transcript, "fake login: read 'hello'", deadline).with_context(
            || format!("{selector}: the provider must be able to read the terminal"),
        )?;
        wait_for_transcript(&transcript, "verification will launch", deadline).with_context(
            || format!("{selector}: Coven must get the terminal back to ask the second consent"),
        )?;
        writer.write_all(b"y\n")?;
        writer.flush()?;

        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                child.kill()?;
                anyhow::bail!(
                    "{selector}: coven setup did not exit after the login finished; transcript:\n{}",
                    transcript.lock().expect("transcript lock")
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(writer);
        drop(pair.master);
        let _ = reader_thread.join();
        assert!(
            status.success(),
            "{selector}: coven setup exited {status:?}; transcript:\n{}",
            transcript.lock().expect("transcript lock")
        );
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn version_probe_refuses_to_run_when_descriptor_cleanup_fails() -> Result<()> {
    use child_descriptors::{SweepFault, SWEEP_FAULT};
    use std::os::fd::AsRawFd;

    let held = tempfile::tempfile()?;
    let request = LaunchRequest {
        executable: "/bin/echo".into(),
        args: vec!["claude 1.2.3".into()],
        current_dir: None,
        env_overrides: Vec::new(),
    };
    let probe =
        || setup::process::probe_version(&request, ProviderId::Claude, Duration::from_secs(2));
    let previous = SWEEP_FAULT.with(|cell| {
        cell.replace(SweepFault {
            #[cfg(target_os = "linux")]
            close_range_unavailable: true,
            mark_fails: Some(held.as_raw_fd()),
        })
    });
    let result = probe();
    SWEEP_FAULT.with(|cell| cell.set(previous));
    assert_eq!(result.unwrap_err().raw_os_error(), Some(libc::EPERM));
    assert_eq!(probe()?.as_deref(), Some("1.2.3"));
    Ok(())
}
