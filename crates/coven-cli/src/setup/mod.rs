pub mod claude;
pub mod codex;
pub mod copilot;
pub(crate) mod process;
mod verify;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use process::{wait_bounded, BoundedProcessResult};
pub use process::{
    Clock, LaunchRequest, ProcessExit, ProcessLauncher, RunningProcess, SystemClock,
    SystemProcessLauncher,
};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderId {
    Codex,
    Claude,
    Copilot,
}

impl ProviderId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Copilot => "copilot",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude Code",
            Self::Copilot => "GitHub Copilot CLI",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum Selector {
    Codex,
    Claude,
    Copilot,
    All,
}

impl Selector {
    fn providers(self) -> &'static [ProviderId] {
        match self {
            Self::Codex => &[ProviderId::Codex],
            Self::Claude => &[ProviderId::Claude],
            Self::Copilot => &[ProviderId::Copilot],
            Self::All => &[ProviderId::Codex, ProviderId::Claude, ProviderId::Copilot],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetupMode {
    Login,
    LoginAndVerify,
    VerifyOnly,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    args: Vec<OsString>,
}

impl CommandSpec {
    pub fn new<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self {
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderDescriptor {
    pub id: ProviderId,
    pub executable: String,
    pub official_install_guidance: String,
    login: Option<CommandSpec>,
    verification: Option<CommandSpec>,
    version: CommandSpec,
}

impl ProviderDescriptor {
    pub fn new(
        id: ProviderId,
        executable: impl Into<String>,
        official_install_guidance: impl Into<String>,
    ) -> Self {
        Self {
            id,
            executable: executable.into(),
            official_install_guidance: official_install_guidance.into(),
            login: None,
            verification: None,
            version: CommandSpec::new(["--version"]),
        }
    }

    pub fn with_login(mut self, command: CommandSpec) -> Self {
        self.login = Some(command);
        self
    }

    pub fn with_verification(mut self, command: CommandSpec) -> Self {
        self.verification = Some(command);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedExecutable {
    pub path: PathBuf,
    pub version: Option<String>,
}

pub trait ExecutableDiscovery {
    fn discover(&self, provider: &ProviderDescriptor) -> io::Result<Option<ResolvedExecutable>>;
}

#[derive(Clone, Debug)]
pub struct SystemExecutableDiscovery {
    path: Option<OsString>,
    pathext: Option<OsString>,
}

impl SystemExecutableDiscovery {
    pub fn from_environment() -> Self {
        Self::from_path(std::env::var_os("PATH"), std::env::var_os("PATHEXT"))
    }

    pub fn from_path(path: Option<OsString>, pathext: Option<OsString>) -> Self {
        Self { path, pathext }
    }
}

impl ExecutableDiscovery for SystemExecutableDiscovery {
    fn discover(&self, provider: &ProviderDescriptor) -> io::Result<Option<ResolvedExecutable>> {
        let executable = Path::new(&provider.executable);
        if executable.components().count() > 1 {
            return executable_is_runnable(executable)
                .then(|| {
                    fs::canonicalize(executable).map(|path| ResolvedExecutable {
                        path,
                        version: None,
                    })
                })
                .transpose();
        }
        let Some(path) = self.path.as_deref() else {
            return Ok(None);
        };
        for directory in std::env::split_paths(path) {
            for name in executable_names(&provider.executable, self.pathext.as_deref()) {
                let candidate = directory.join(name);
                if executable_is_runnable(&candidate) {
                    return fs::canonicalize(candidate).map(|path| {
                        Some(ResolvedExecutable {
                            path,
                            version: None,
                        })
                    });
                }
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetupAction {
    Login,
    Verification,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsentRequest {
    pub provider: ProviderId,
    pub action: SetupAction,
    pub command: String,
    pub notice: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConsentDecision {
    Accepted,
    Declined,
    Cancelled,
}

pub trait Confirmer {
    fn confirm(&mut self, request: &ConsentRequest) -> io::Result<ConsentDecision>;
}

pub struct SystemConfirmer;

impl Confirmer for SystemConfirmer {
    fn confirm(&mut self, request: &ConsentRequest) -> io::Result<ConsentDecision> {
        let action = match request.action {
            SetupAction::Login => "login",
            SetupAction::Verification => "verification",
        };
        let mut stderr = io::stderr().lock();
        let stdin = io::stdin();
        loop {
            writeln!(stderr, "{}", request.notice)?;
            write!(
                stderr,
                "{} {action} will launch `{}` with direct terminal access. Continue? [y/N] ",
                request.provider.label(),
                request.command
            )?;
            stderr.flush()?;
            let mut answer = String::new();
            match stdin.read_line(&mut answer) {
                Ok(_) => {
                    if let Some(decision) = consent_answer(&answer) {
                        return Ok(decision);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(ConsentDecision::Cancelled);
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// Only a submitted but unrecognized answer should prompt again.
fn consent_answer(answer: &str) -> Option<ConsentDecision> {
    // read_line can return bytes at EOF even when Enter was never pressed.
    if !answer.ends_with('\n') {
        return Some(ConsentDecision::Cancelled);
    }
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(ConsentDecision::Accepted),
        "n" | "no" | "" => Some(ConsentDecision::Declined),
        _ => None,
    }
}

#[test]
fn provider_consent_requires_a_submitted_answer() {
    use ConsentDecision::{Accepted, Cancelled, Declined};

    for partial in ["", "y", "yes", " YES ", "y\r", "n", "maybe"] {
        assert_eq!(consent_answer(partial), Some(Cancelled), "{partial:?}");
    }
    for yes in ["y\n", " YES \r\n"] {
        assert_eq!(consent_answer(yes), Some(Accepted));
    }
    for no in ["n\n", " No \r\n", "\n"] {
        assert_eq!(consent_answer(no), Some(Declined));
    }
    assert_eq!(consent_answer("maybe\n"), None);
}

pub trait TerminalState {
    fn is_interactive(&self) -> bool;
}

pub struct SystemTerminalState;

impl TerminalState for SystemTerminalState {
    fn is_interactive(&self) -> bool {
        io::stdin().is_terminal() && io::stdout().is_terminal() && io::stderr().is_terminal()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Completed,
    NotInstalled,
    Declined,
    Cancelled,
    ProviderFailed,
    TimedOut,
    NonTty,
    VerificationFailed,
}

#[derive(Clone, Eq, PartialEq)]
pub struct ProviderResult {
    pub provider: ProviderId,
    pub outcome: Outcome,
    duration: Duration,
    version: Option<String>,
    install_guidance: Option<String>,
}

impl fmt::Debug for ProviderResult {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderResult")
            .field("provider", &self.provider)
            .field("outcome", &self.outcome)
            .field("duration", &self.duration)
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SetupSummary {
    pub results: Vec<ProviderResult>,
}

impl SetupSummary {
    pub fn completed(&self) -> bool {
        !self.results.is_empty()
            && self
                .results
                .iter()
                .all(|result| result.outcome == Outcome::Completed)
    }
}

pub struct SetupOptions {
    pub selector: Selector,
    pub mode: SetupMode,
    pub timeout: Duration,
    pub report_json: Option<PathBuf>,
    pub candidate_commit: String,
}

pub struct SetupRuntime<'a> {
    pub discovery: &'a dyn ExecutableDiscovery,
    pub confirmer: &'a mut dyn Confirmer,
    pub terminal: &'a dyn TerminalState,
    pub clock: &'a dyn Clock,
    pub launcher: &'a mut dyn ProcessLauncher,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SetupError {
    Exists,
    RequiresVerification,
    Incomplete(Outcome),
    Rejected,
    PublicationFailed,
    ReportRequiresSingleProvider,
    UnsupportedProvider,
}

impl fmt::Display for SetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Exists => "setup report destination already exists",
            Self::RequiresVerification => "setup reports are available only for verification modes",
            Self::Incomplete(outcome) => {
                return write!(
                    formatter,
                    "setup did not complete ({}). No report was written.",
                    outcome_name(*outcome)
                );
            }
            Self::Rejected => "setup report failed privacy validation",
            Self::PublicationFailed => "setup report could not be published",
            Self::ReportRequiresSingleProvider => {
                "setup reports require selecting exactly one provider"
            }
            Self::UnsupportedProvider => {
                "the selected setup provider is not available in this build"
            }
        })
    }
}

impl std::error::Error for SetupError {}

pub fn run_setup(
    options: &SetupOptions,
    providers: &[ProviderDescriptor],
    runtime: &mut SetupRuntime<'_>,
) -> Result<SetupSummary, SetupError> {
    if let Some(path) = options.report_json.as_deref() {
        if options.mode == SetupMode::Login {
            return Err(SetupError::RequiresVerification);
        }
        if path.exists() {
            return Err(SetupError::Exists);
        }
    }

    let provider_ids = options.selector.providers();
    if options.report_json.is_some() && provider_ids.len() != 1 {
        return Err(SetupError::ReportRequiresSingleProvider);
    }
    if provider_ids
        .iter()
        .any(|provider_id| !providers.iter().any(|provider| provider.id == *provider_id))
    {
        return Err(SetupError::UnsupportedProvider);
    }
    let mut results = Vec::with_capacity(provider_ids.len());
    if !runtime.terminal.is_interactive() {
        results.extend(provider_ids.iter().copied().map(|provider| ProviderResult {
            provider,
            outcome: Outcome::NonTty,
            duration: Duration::ZERO,
            version: None,
            install_guidance: None,
        }));
    } else {
        for provider_id in provider_ids {
            let provider = providers
                .iter()
                .find(|provider| provider.id == *provider_id)
                .expect("provider registration was validated before setup");
            results.push(run_provider(options, provider, runtime));
        }
    }

    let summary = SetupSummary { results };
    if let Some(path) = options.report_json.as_deref() {
        publish_report(path, &summary, &options.candidate_commit)?;
    }
    Ok(summary)
}

pub fn render_human(summary: &SetupSummary, output: &mut dyn Write) -> io::Result<()> {
    for result in &summary.results {
        writeln!(
            output,
            "{}: {}",
            result.provider.label(),
            outcome_name(result.outcome)
        )?;
        if result.outcome == Outcome::NotInstalled {
            if let Some(guidance) = result.install_guidance.as_deref() {
                writeln!(output, "{guidance}")?;
            }
        }
    }
    Ok(())
}

/// Explain incomplete setup on stderr without changing stdout or the report.
/// Do not replay a provider command or infer whether login already succeeded.
pub fn render_recovery(summary: &SetupSummary, output: &mut dyn Write) -> io::Result<()> {
    for result in &summary.results {
        let name = result.provider.label();
        let selector = result.provider.as_str();
        match result.outcome {
            Outcome::Completed | Outcome::NotInstalled => continue,
            Outcome::NonTty => {
                // Terminal admission precedes all provider discovery.
                writeln!(
                    output,
                    "Setup needs an interactive terminal. No provider ran."
                )?;
                writeln!(
                    output,
                    "Retry the same command without redirecting stdin, stdout or stderr."
                )?;
                return writeln!(
                    output,
                    "To check local readiness without signing in, run `coven doctor`."
                );
            }
            Outcome::Declined | Outcome::Cancelled => {
                writeln!(output, "{name}: Run `coven doctor` to check readiness. If you need to sign in, run `coven setup {selector}` when ready.")?;
            }
            Outcome::ProviderFailed => {
                writeln!(output, "{name}: Run `coven doctor` to check the installation. Check sign-in with the provider before retrying `coven setup {selector}`.")?;
            }
            Outcome::TimedOut => {
                writeln!(output, "{name}: Setup timed out. Run `coven doctor` and check sign-in with the provider before retrying.")?;
            }
            Outcome::VerificationFailed => {
                writeln!(output, "{name}: Check `coven doctor` and the provider's network availability. Verification is optional and may incur charges.")?;
            }
        }
    }
    Ok(())
}

fn run_provider(
    options: &SetupOptions,
    provider: &ProviderDescriptor,
    runtime: &mut SetupRuntime<'_>,
) -> ProviderResult {
    let provider_started = runtime.clock.now();
    let executable = match runtime.discovery.discover(provider) {
        Ok(Some(executable)) => executable,
        Ok(None) => {
            return result(
                provider.id,
                Outcome::NotInstalled,
                provider_started,
                None,
                Some(provider.official_install_guidance.clone()),
                runtime.clock,
            );
        }
        Err(_) => {
            return result(
                provider.id,
                Outcome::ProviderFailed,
                provider_started,
                None,
                None,
                runtime.clock,
            );
        }
    };

    let action_result = match options.mode {
        SetupMode::Login => run_action(
            provider,
            executable.path.as_path(),
            provider.login.as_ref(),
            None,
            SetupAction::Login,
            options.timeout,
            runtime,
        ),
        SetupMode::VerifyOnly => run_action(
            provider,
            executable.path.as_path(),
            provider.verification.as_ref(),
            options.report_json.as_ref().map(|_| VersionResolution {
                command: &provider.version,
                cached: executable.version.as_deref(),
            }),
            SetupAction::Verification,
            options.timeout,
            runtime,
        ),
        SetupMode::LoginAndVerify => {
            let login = run_action(
                provider,
                executable.path.as_path(),
                provider.login.as_ref(),
                None,
                SetupAction::Login,
                options.timeout,
                runtime,
            );
            if login.outcome == Outcome::Completed {
                run_action(
                    provider,
                    executable.path.as_path(),
                    provider.verification.as_ref(),
                    options.report_json.as_ref().map(|_| VersionResolution {
                        command: &provider.version,
                        cached: executable.version.as_deref(),
                    }),
                    SetupAction::Verification,
                    options.timeout,
                    runtime,
                )
            } else {
                login
            }
        }
    };
    result(
        provider.id,
        action_result.outcome,
        provider_started,
        action_result.version,
        None,
        runtime.clock,
    )
}

struct ActionResult {
    outcome: Outcome,
    version: Option<String>,
}

struct VersionResolution<'a> {
    command: &'a CommandSpec,
    cached: Option<&'a str>,
}

fn run_action(
    provider: &ProviderDescriptor,
    executable: &Path,
    command: Option<&CommandSpec>,
    version_resolution: Option<VersionResolution<'_>>,
    action: SetupAction,
    timeout: Duration,
    runtime: &mut SetupRuntime<'_>,
) -> ActionResult {
    let Some(command) = command else {
        return action_result(failure_outcome(action));
    };
    let consent = ConsentRequest {
        provider: provider.id,
        action,
        command: display_command(&provider.executable, &command.args),
        notice: match action {
            SetupAction::Login => {
                "Coven will hand the terminal directly to the provider-owned login command."
                    .to_owned()
            }
            SetupAction::Verification => {
                "Verification requires network access and may incur provider usage or cost."
                    .to_owned()
            }
        },
    };
    match runtime.confirmer.confirm(&consent) {
        Ok(ConsentDecision::Accepted) => {}
        Ok(ConsentDecision::Declined) => return action_result(Outcome::Declined),
        Ok(ConsentDecision::Cancelled) => return action_result(Outcome::Cancelled),
        Err(_) => return action_result(Outcome::Cancelled),
    }
    let ephemeral_state = if action == SetupAction::Verification {
        match verify::EphemeralState::create() {
            Ok(state) => Some(state),
            Err(_error) => {
                #[cfg(test)]
                trace_setup_test_failure("create verification state", &_error);
                return action_result(failure_outcome(action));
            }
        }
    } else {
        None
    };
    let request = LaunchRequest {
        executable: executable.to_path_buf(),
        args: command.args.clone(),
        current_dir: ephemeral_state
            .as_ref()
            .map(|state| state.current_dir().to_path_buf()),
        env_overrides: ephemeral_state
            .as_ref()
            .map(verify::EphemeralState::env_overrides)
            .unwrap_or_default(),
    };
    let requires_version = version_resolution.is_some();
    let version = version_resolution.and_then(|resolution| {
        resolution.cached.map(str::to_owned).or_else(|| {
            let version_request = LaunchRequest {
                args: resolution.command.args.clone(),
                ..request.clone()
            };
            // Discovery pins the canonical executable, whose filename may be
            // npm-loader.js or a numeric install path rather than its brand.
            let version = process::probe_version(
                &version_request,
                provider.id,
                timeout.min(Duration::from_secs(2)),
            );
            #[cfg(test)]
            match &version {
                Ok(None) => {
                    eprintln!("setup fixture failure: phase=version probe result=Ok(None)");
                }
                Err(error) => trace_setup_test_failure("version probe", error),
                Ok(Some(_)) => {}
            }
            version.unwrap_or_default()
        })
    });
    // Required report metadata must be usable before a potentially billable
    // verification turn. Consent still precedes every provider command.
    if requires_version
        && version
            .as_deref()
            .is_none_or(|value| !valid_report_version(value))
    {
        return ActionResult {
            outcome: failure_outcome(action),
            version,
        };
    }
    let mut process = match runtime.launcher.launch(&request) {
        Ok(process) => process,
        Err(_error) => {
            #[cfg(test)]
            trace_setup_test_failure("launch", &_error);
            return action_result(failure_outcome(action));
        }
    };
    let outcome = match wait_bounded(process.as_mut(), runtime.clock, timeout) {
        Ok(BoundedProcessResult::TimedOut) => Outcome::TimedOut,
        Ok(BoundedProcessResult::Exited(ProcessExit::Exited(0))) => Outcome::Completed,
        Ok(BoundedProcessResult::Exited(ProcessExit::Exited(_))) => failure_outcome(action),
        Ok(BoundedProcessResult::Exited(ProcessExit::Signalled)) => Outcome::Cancelled,
        Err(_error) => {
            #[cfg(test)]
            trace_setup_test_failure("wait and terminate", &_error);
            failure_outcome(action)
        }
    };
    drop(process);
    if let Some(state) = ephemeral_state {
        if let Err(_error) = state.cleanup() {
            #[cfg(test)]
            trace_setup_test_failure("clean verification state", &_error);
            return action_result(failure_outcome(action));
        }
    }
    ActionResult { outcome, version }
}

#[cfg(test)]
fn trace_setup_test_failure(phase: &str, error: &io::Error) {
    // Keep the failed native seam without exposing provider text or private paths.
    eprintln!(
        "setup fixture failure: phase={phase} kind={:?} os_code={:?}",
        error.kind(),
        error.raw_os_error()
    );
}

fn action_result(outcome: Outcome) -> ActionResult {
    ActionResult {
        outcome,
        version: None,
    }
}

fn failure_outcome(action: SetupAction) -> Outcome {
    match action {
        SetupAction::Login => Outcome::ProviderFailed,
        SetupAction::Verification => Outcome::VerificationFailed,
    }
}

fn result(
    provider: ProviderId,
    outcome: Outcome,
    started: Duration,
    version: Option<String>,
    install_guidance: Option<String>,
    clock: &dyn Clock,
) -> ProviderResult {
    ProviderResult {
        provider,
        outcome,
        duration: clock.now().saturating_sub(started),
        version,
        install_guidance,
    }
}

fn display_command(executable: &str, args: &[OsString]) -> String {
    std::iter::once(executable.to_owned())
        .chain(
            args.iter()
                .map(|argument| argument.to_string_lossy().into_owned()),
        )
        .collect::<Vec<_>>()
        .join(" ")
}

fn outcome_name(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Completed => "completed",
        Outcome::NotInstalled => "not_installed",
        Outcome::Declined => "declined",
        Outcome::Cancelled => "cancelled",
        Outcome::ProviderFailed => "provider_failed",
        Outcome::TimedOut => "timed_out",
        Outcome::NonTty => "non_tty",
        Outcome::VerificationFailed => "verification_failed",
    }
}

fn executable_names(executable: &str, pathext: Option<&OsStr>) -> Vec<OsString> {
    #[cfg(windows)]
    {
        let path = Path::new(executable);
        if path.extension().is_some() {
            return vec![OsString::from(executable)];
        }
        let extensions = pathext
            .and_then(OsStr::to_str)
            .unwrap_or(".COM;.EXE;.BAT;.CMD");
        let mut names = extensions
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| OsString::from(format!("{executable}{extension}")))
            .collect::<Vec<_>>();
        names.push(OsString::from(executable));
        names
    }

    #[cfg(not(windows))]
    {
        let _ = pathext;
        vec![OsString::from(executable)]
    }
}

// Same predicate as `crate::install_conflict::is_runnable`, kept local because
// tests/setup_cli.rs compiles this module standalone via `#[path]`, where the
// rest of the crate is not available.
#[cfg(unix)]
fn executable_is_runnable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable_is_runnable(path: &Path) -> bool {
    path.is_file()
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SetupReport {
    harness: ProviderId,
    cli_version: String,
    platform: String,
    candidate_commit: String,
    duration: u64,
    exit_class: Outcome,
    completed: bool,
}

fn publish_report(
    destination: &Path,
    summary: &SetupSummary,
    candidate_commit: &str,
) -> Result<(), SetupError> {
    let result = summary
        .results
        .first()
        .filter(|_| summary.results.len() == 1)
        .ok_or(SetupError::ReportRequiresSingleProvider)?;
    if result.outcome != Outcome::Completed {
        // An unusable version can stop verification before a provider turn.
        // Only render the fixed outcome name, never provider text or metadata.
        if result.outcome == Outcome::VerificationFailed
            && result
                .version
                .as_deref()
                .is_none_or(|version| !valid_report_version(version))
        {
            return Err(SetupError::Rejected);
        }
        return Err(SetupError::Incomplete(result.outcome));
    }
    let report = SetupReport {
        harness: result.provider,
        cli_version: result.version.clone().ok_or(SetupError::Rejected)?,
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        candidate_commit: candidate_commit.to_owned(),
        duration: result.duration.as_millis().try_into().unwrap_or(u64::MAX),
        exit_class: result.outcome,
        completed: result.outcome == Outcome::Completed,
    };
    validate_report(&report)?;
    let bytes = serde_json::to_vec_pretty(&report).map_err(|_| SetupError::Rejected)?;
    let decoded: SetupReport = serde_json::from_slice(&bytes).map_err(|_| SetupError::Rejected)?;
    validate_report(&decoded)?;

    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    let file_name = destination
        .file_name()
        .and_then(OsStr::to_str)
        .filter(|name| !name.is_empty())
        .ok_or(SetupError::Rejected)?;
    let staged = parent.join(format!(".{file_name}.{}.tmp", Uuid::new_v4()));
    let publish_result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&staged)
            .map_err(|_| SetupError::PublicationFailed)?;
        file.write_all(&bytes)
            .map_err(|_| SetupError::PublicationFailed)?;
        file.sync_all().map_err(|_| SetupError::PublicationFailed)?;
        drop(file);

        let staged_bytes = fs::read(&staged).map_err(|_| SetupError::PublicationFailed)?;
        let staged_report: SetupReport =
            serde_json::from_slice(&staged_bytes).map_err(|_| SetupError::Rejected)?;
        validate_report(&staged_report)?;
        atomic_publish_noclobber(&staged, destination)?;
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if publish_result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    publish_result
}

fn validate_report(report: &SetupReport) -> Result<(), SetupError> {
    if !valid_report_version(&report.cli_version)
        || !safe_report_value(&report.platform)
        || !valid_commit(&report.candidate_commit)
        || report.completed != (report.exit_class == Outcome::Completed)
    {
        return Err(SetupError::Rejected);
    }
    Ok(())
}

fn valid_report_version(value: &str) -> bool {
    process::valid_version(value) && safe_report_value(value)
}

fn safe_report_value(value: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "oauth",
        "account",
        "token",
        "model",
        "cookie",
        "authorization",
        "bearer",
    ];
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-'))
        && !FORBIDDEN
            .iter()
            .any(|forbidden| value.to_ascii_lowercase().contains(forbidden))
}

fn valid_commit(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(unix)]
fn atomic_publish_noclobber(staged: &Path, destination: &Path) -> Result<(), SetupError> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};

    renameat_with(CWD, staged, CWD, destination, RenameFlags::NOREPLACE).map_err(|error| {
        if error == rustix::io::Errno::EXIST {
            SetupError::Exists
        } else {
            SetupError::PublicationFailed
        }
    })
}

#[cfg(windows)]
fn atomic_publish_noclobber(staged: &Path, destination: &Path) -> Result<(), SetupError> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    fn wide_path(path: &Path) -> Result<Vec<u16>, SetupError> {
        let mut wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
        if wide.contains(&0) {
            return Err(SetupError::Rejected);
        }
        wide.push(0);
        Ok(wide)
    }

    let staged = wide_path(staged)?;
    let destination = wide_path(destination)?;
    if unsafe {
        MoveFileExW(
            staged.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } != 0
    {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error().map(|code| code as u32) {
        Some(ERROR_ALREADY_EXISTS | ERROR_FILE_EXISTS) => Err(SetupError::Exists),
        _ => Err(SetupError::PublicationFailed),
    }
}

#[cfg(not(any(unix, windows)))]
fn atomic_publish_noclobber(_staged: &Path, _destination: &Path) -> Result<(), SetupError> {
    Err(SetupError::PublicationFailed)
}

#[cfg(all(test, windows))]
mod windows_atomic_publish_tests {
    use super::{atomic_publish_noclobber, SetupError};
    use std::fs;

    #[test]
    fn atomic_publish_never_replaces_an_existing_destination() {
        let temp = tempfile::tempdir().expect("temporary directory");
        let staged = temp.path().join("staged.json");
        let destination = temp.path().join("report.json");
        fs::write(&staged, b"new").expect("staged report");
        fs::write(&destination, b"existing").expect("existing report");

        let error = atomic_publish_noclobber(&staged, &destination)
            .expect_err("existing destination must be preserved");

        assert!(matches!(error, SetupError::Exists));
        assert_eq!(fs::read(&destination).expect("destination"), b"existing");
        assert_eq!(fs::read(&staged).expect("staged"), b"new");
    }
}
