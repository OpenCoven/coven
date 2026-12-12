//! Admission for a launch under a scoped read envelope (`r0-read.2`): what the
//! daemon checks and prepares before the harness starts (coven#857, step 2).
//!
//! - The installed harness must report one of the versions the envelope was
//!   proven against.
//! - Its resolved executable must match the selected native binary's SHA-256
//!   before even its version probe runs, at preflight and again at admission.
//! - The owner's API key must be saved ([`super::credential`]).
//! - The harness starts in an empty folder with a home of its own. Both sit
//!   in a new private folder under the system's temporary folder, never under
//!   `COVEN_HOME`: the harness writes into its home, and the whole folder is
//!   removed when the launch ends.
//! - Its environment holds only the variables the envelope names. The launch
//!   clears everything else.
//! - The reader protects `COVEN_HOME`, the launch folder, and the owner's
//!   harness configuration and credential folders.
//! - The attempt's channel is opened, and the harness is pointed at its MCP
//!   configuration.
//! - No machine policy for the harness exists (#1608). Claude Code loads its
//!   managed settings, managed MCP configuration and managed preferences
//!   whatever `--setting-sources` says, and they can add hooks, permissions
//!   and environment the envelope never granted.

use super::protected_paths;
use std::fmt;
use std::fs::{self, DirBuilder};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::channel::Channel;
use super::credential;
use super::open::ScopedReader;
use super::scope::RootKind;
use super::service::{Gate, Limits, Operation, Service};
use super::Refusal;
use crate::automations::runtime_envelope::{RuntimeEnvelope, ServiceBinding};

/// How long the harness has to report its version.
const VERSION_TIME: Duration = Duration::from_secs(10);
/// The most version output read.
const VERSION_BYTES: u64 = 4096;
/// The native Claude Code 2.1.305 darwin-arm64 executable selected in #1608.
/// Other builds need their own tuple and evidence, even at the same version.
const HARNESS_BINARY_SHA256: &str =
    "ea3ea3c08d2a9634a4651e687fcf900d410c489bce2b00f22bd7352b91ba704f";

/// Where Claude Code 2.1.305 reads machine policy on this platform. Each is
/// loaded as `policySettings`, which the harness always adds to its setting
/// sources, so the envelope's arguments cannot exclude it. Per-user managed
/// preferences live in a folder per user under `/Library/Managed
/// Preferences`, so that folder is a root too.
#[cfg(target_os = "macos")]
const MACHINE_POLICY: &[&str] = &[
    "/Library/Application Support/ClaudeCode",
    "/Library/Managed Preferences/com.anthropic.claudecode.plist",
];
#[cfg(not(target_os = "macos"))]
const MACHINE_POLICY: &[&str] = &["/etc/claude-code"];
/// The managed preferences domain, looked for in each per-user folder.
#[cfg(target_os = "macos")]
const MANAGED_PREFERENCES: (&str, &str) = (
    "/Library/Managed Preferences",
    "com.anthropic.claudecode.plist",
);

#[cfg(test)]
thread_local! {
    /// Stands in for the machine's policy paths and managed preferences
    /// folder in tests.
    static MACHINE_POLICY_OVERRIDE: std::cell::RefCell<Option<(Vec<PathBuf>, Option<PathBuf>)>> =
        const { std::cell::RefCell::new(None) };
    /// Expected bytes of explicitly constructed stand-ins, captured by the
    /// fixture writer. Validation never refreshes these expectations.
    static HARNESS_BINARY_OVERRIDES: std::cell::RefCell<std::collections::BTreeMap<PathBuf, String>> =
        const { std::cell::RefCell::new(std::collections::BTreeMap::new()) };
}

/// Makes this thread's admissions look for machine policy at `paths`, and
/// for per-user managed preferences under `preferences`.
#[cfg(test)]
pub(crate) fn set_machine_policy_for_test(paths: Vec<PathBuf>, preferences: Option<PathBuf>) {
    MACHINE_POLICY_OVERRIDE.with(|cell| *cell.borrow_mut() = Some((paths, preferences)));
}

/// Pins a stand-in when its fixture creates it, without bypassing the real
/// digest comparison. Replacing its bytes afterwards must still refuse.
#[cfg(test)]
pub(crate) fn pin_harness_for_test(program: &Path) {
    let program = fs::canonicalize(program).expect("the fixture's harness resolves");
    let digest = binary_digest(&program).expect("the fixture's harness is readable");
    HARNESS_BINARY_OVERRIDES.with(|cell| {
        cell.borrow_mut().insert(program, digest);
    });
}

/// The machine policy paths, and the managed preferences folder whose
/// per-user subfolders may hold the harness's domain.
fn machine_policy_paths() -> (Vec<PathBuf>, Option<PathBuf>) {
    #[cfg(test)]
    if let Some(paths) = MACHINE_POLICY_OVERRIDE.with(|cell| cell.borrow().clone()) {
        return paths;
    }
    let paths = MACHINE_POLICY.iter().map(PathBuf::from).collect();
    #[cfg(target_os = "macos")]
    let preferences = Some(PathBuf::from(MANAGED_PREFERENCES.0));
    #[cfg(not(target_os = "macos"))]
    let preferences = None;
    (paths, preferences)
}

/// The first machine policy source that exists, or that cannot be shown
/// absent. A path that cannot be inspected counts as present.
fn machine_policy() -> Option<PathBuf> {
    let present = |path: &Path| match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    };
    let (paths, preferences) = machine_policy_paths();
    if let Some(path) = paths.into_iter().find(|path| present(path)) {
        return Some(path);
    }
    let preferences = preferences?;
    let users = match fs::read_dir(&preferences) {
        Ok(users) => users,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(preferences),
    };
    for user in users {
        let Ok(user) = user else {
            return Some(preferences);
        };
        // Global preferences for unrelated domains are files, not per-user
        // folders. Probing beneath one returns ENOTDIR, which must not invent
        // Claude policy. Follow directory links so their policy still counts.
        match fs::metadata(user.path()) {
            Ok(metadata) if !metadata.is_dir() => continue,
            Ok(_) => {}
            Err(_) => return Some(user.path()),
        }
        let domain = user.path().join("com.anthropic.claudecode.plist");
        if present(&domain) {
            return Some(domain);
        }
    }
    None
}

/// Why a scoped read launch was not admitted. Each message says what to do.
#[derive(Debug)]
pub(crate) enum AdmissionError {
    /// The envelope has no scoped read service.
    NotScoped,
    BinaryUnreadable(String),
    BinaryNotAdmitted {
        found: String,
        admitted: String,
    },
    VersionUnreadable(String),
    VersionNotAdmitted {
        found: String,
        admitted: &'static [&'static str],
    },
    KeyMissing,
    /// Machine policy for the harness exists at this path (#1608).
    MachinePolicy(PathBuf),
    /// The project folder is the filesystem root, the owner's home, or holds
    /// the owner's home (#1608).
    ProjectUnsupported(PathBuf),
    /// `COVEN_HOME` is too long for the channel's socket path.
    HomeTooLong {
        bytes: usize,
        limit: usize,
    },
    /// The grant or the project folder cannot be served.
    Grant(Refusal),
    ProjectMismatch,
    Setup(anyhow::Error),
}

impl fmt::Display for AdmissionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotScoped => write!(f, "this envelope does not run under the scoped read service"),
            Self::BinaryUnreadable(why) => write!(
                f,
                "could not verify the installed Claude Code binary ({why}); use the dedicated native build selected for this Runtime Authority tuple"
            ),
            Self::BinaryNotAdmitted { found, admitted } => write!(
                f,
                "Claude Code binary sha256 {found} has not been checked for Runtime Authority runs; this tuple requires sha256 {admitted}"
            ),
            Self::VersionUnreadable(why) => write!(
                f,
                "could not read the installed Claude Code version ({why}); check that `claude --version` works"
            ),
            Self::VersionNotAdmitted { found, admitted } => write!(
                f,
                "Claude Code {found} has not been checked for Runtime Authority runs; this Coven admits {}",
                admitted.join(", ")
            ),
            Self::KeyMissing => write!(
                f,
                "Runtime Authority runs need the owner's Anthropic API key; save it with `coven automations api-key set`"
            ),
            Self::MachinePolicy(path) => write!(
                f,
                "Claude Code loads machine policy from {} whatever a launch says, so Runtime Authority runs are not admitted while it exists",
                path.display()
            ),
            Self::ProjectUnsupported(path) => write!(
                f,
                "{} is not a project folder: a Runtime Authority run may not read the filesystem root, the owner's home or a folder that holds it; launch from the project itself",
                path.display()
            ),
            Self::HomeTooLong { bytes, limit } => write!(
                f,
                "the scoped read channel's socket path would be {bytes} bytes, and this platform allows {limit}; use a shorter COVEN_HOME"
            ),
            Self::Grant(refusal) => write!(
                f,
                "the grant cannot be served over this project folder ({})",
                refusal.code()
            ),
            Self::ProjectMismatch => write!(f, "the directory opened by the reader differs from the authorized enrollment"),
            Self::Setup(error) => write!(f, "could not prepare the launch: {error:#}"),
        }
    }
}

impl std::error::Error for AdmissionError {}

impl From<anyhow::Error> for AdmissionError {
    fn from(error: anyhow::Error) -> Self {
        Self::Setup(error)
    }
}

/// What a scoped read launch needs, from the daemon.
pub(crate) struct Request<'a> {
    pub coven_home: &'a Path,
    pub envelope: &'static RuntimeEnvelope,
    /// The resolved harness executable.
    pub program: &'a Path,
    /// The `coven` executable the harness launches as the relay.
    pub relay: &'a Path,
    /// The grant's validated profile scopes.
    pub scopes: &'a [Value],
    /// The project folder the scopes are relative to.
    pub project: &'a Path,
    pub checkout: &'a crate::projects::ResolvedRoot,
    /// The owner's home, whose harness folders are protected.
    pub owner_home: Option<&'a Path>,
    /// When the run ends, if it has a deadline.
    pub deadline: Option<Instant>,
}

/// An admitted launch, ready to start. Dropping it, or [`Prepared::finish`],
/// closes the channel and removes the launch folder.
pub(crate) struct Prepared {
    pub program: PathBuf,
    /// The envelope's arguments and `--mcp-config`. The model, the familiar's
    /// preamble and `-- <prompt>` follow.
    pub args: Vec<String>,
    /// The harness's whole environment.
    pub environment: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// The version the harness reported.
    pub version: String,
    channel: Option<Channel>,
    launch: IsolatedLaunch,
}

impl Prepared {
    /// Ends the launch: closes the channel, returns what each tool call did,
    /// and removes the launch folder.
    pub(crate) fn finish(mut self) -> Vec<Operation> {
        self.channel.take().map(Channel::close).unwrap_or_default()
    }

    pub(crate) fn launch_root(&self) -> &Path {
        self.launch.root()
    }
}

/// Admits and prepares one launch. Only the automations module calls it: the
/// daemon's one caller is `trusted_launch::prepare_for_spawn`, which supplies the
/// store gate.
pub(in crate::automations) fn prepare(
    request: Request<'_>,
    gate: Box<dyn Gate>,
) -> Result<Prepared, AdmissionError> {
    let envelope = request.envelope;
    let service = envelope.service.as_ref().ok_or(AdmissionError::NotScoped)?;
    if let Some(path) = machine_policy() {
        return Err(AdmissionError::MachinePolicy(path));
    }
    supported_project(request.project, request.owner_home)?;
    let program = admitted_binary(request.program)?;
    let launch = IsolatedLaunch::create(request.coven_home)?;
    let version = installed_version(&program, &launch.home(), VERSION_TIME)?;
    if !envelope.harness_versions.contains(&version.as_str()) {
        return Err(AdmissionError::VersionNotAdmitted {
            found: version,
            admitted: envelope.harness_versions,
        });
    }
    let key = credential::load(request.coven_home)?.ok_or(AdmissionError::KeyMissing)?;
    let environment = environment(service, &program, &launch.home(), &key)?;
    let protected = protected_paths(request.coven_home, request.owner_home, launch.root());
    let protected: Vec<&Path> = protected.iter().map(PathBuf::as_path).collect();
    let reader = ScopedReader::new(
        request.scopes,
        &[(RootKind::Project, request.project)],
        &protected,
        service.policy,
    )
    .map_err(AdmissionError::Grant)?;
    if !reader.matches_checkout(request.checkout)? {
        return Err(AdmissionError::ProjectMismatch);
    }
    let limits = Limits {
        operation: service.operation_time,
        deadline: request.deadline,
    };
    let channel = Channel::open(
        &super::channel::runtime_dir(request.coven_home),
        request.relay,
        |gate| Service::new(reader, gate, limits),
        gate,
    )?;
    let mut args: Vec<String> = envelope.args.iter().map(|arg| (*arg).to_owned()).collect();
    args.push("--mcp-config".to_owned());
    args.push(text(channel.config_path())?);
    Ok(Prepared {
        program,
        args,
        environment,
        cwd: launch.cwd(),
        version,
        channel: Some(channel),
        launch,
    })
}

/// What admission checks that needs no grant: the envelope runs the scoped
/// read service, `COVEN_HOME` leaves room for the channel's socket path,
/// the installed harness matches the selected binary and reports an admitted
/// version, the owner's API key is saved, and no machine policy for the harness
/// exists. The trusted
/// adapter runs this before it decides
/// and consumes a Threads decision, so a refusal here burns none. Returns
/// the version the harness reported.
pub(crate) fn preflight(
    coven_home: &Path,
    envelope: &'static RuntimeEnvelope,
    program: &Path,
) -> Result<String, AdmissionError> {
    envelope.service.as_ref().ok_or(AdmissionError::NotScoped)?;
    let (bytes, limit) = super::channel::socket_path_bytes(coven_home);
    if bytes > limit {
        return Err(AdmissionError::HomeTooLong { bytes, limit });
    }
    if let Some(path) = machine_policy() {
        return Err(AdmissionError::MachinePolicy(path));
    }
    let program = admitted_binary(program)?;
    let launch = IsolatedLaunch::create(coven_home)?;
    let version = installed_version(&program, &launch.home(), VERSION_TIME)?;
    if !envelope.harness_versions.contains(&version.as_str()) {
        return Err(AdmissionError::VersionNotAdmitted {
            found: version,
            admitted: envelope.harness_versions,
        });
    }
    credential::load(coven_home)?.ok_or(AdmissionError::KeyMissing)?;
    Ok(version)
}

/// Resolves and verifies the executable before any invocation, including
/// `--version`. The same absolute target is then used for execution: a
/// relative PATH entry or an installation symlink cannot resolve differently
/// in the isolated working folder. Prepare repeats this check after preflight.
pub(super) fn admitted_binary(program: &Path) -> Result<PathBuf, AdmissionError> {
    let program = fs::canonicalize(program)
        .map_err(|error| AdmissionError::BinaryUnreadable(error.to_string()))?;
    let found = binary_digest(&program)?;
    let admitted = HARNESS_BINARY_SHA256.to_owned();
    #[cfg(test)]
    let admitted = HARNESS_BINARY_OVERRIDES
        .with(|cell| cell.borrow().get(&program).cloned())
        .unwrap_or(admitted);
    if found != admitted {
        return Err(AdmissionError::BinaryNotAdmitted { found, admitted });
    }
    Ok(program)
}

/// Hashes the entire executable with bounded memory. Refuse non-files before
/// opening them, so a path naming a FIFO cannot hang admission.
fn binary_digest(program: &Path) -> Result<String, AdmissionError> {
    let unreadable = |error: std::io::Error| AdmissionError::BinaryUnreadable(error.to_string());
    if !fs::metadata(program).map_err(unreadable)?.is_file() {
        return Err(AdmissionError::BinaryUnreadable(
            "the executable is not a regular file".to_owned(),
        ));
    }
    let mut file = fs::File::open(program).map_err(unreadable)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let bytes = match file.read(&mut buffer) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(unreadable(error)),
        };
        if bytes == 0 {
            break;
        }
        digest.update(&buffer[..bytes]);
    }
    let mut output = String::with_capacity(64);
    for byte in digest.finalize() {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        output.push(char::from(HEX[usize::from(byte >> 4)]));
        output.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(output)
}

/// The version `program --version` reports, run with nothing in its
/// environment but its own folder on `PATH`, `home` and no auto-update.
fn installed_version(
    program: &Path,
    home: &Path,
    limit: Duration,
) -> Result<String, AdmissionError> {
    let unreadable = |why: &str| AdmissionError::VersionUnreadable(why.to_owned());
    let mut child = crate::pty_runner::sealed_command(program)
        .arg("--version")
        .env_clear()
        .env("HOME", home)
        .env("PATH", search_path(program)?)
        .env("DISABLE_AUTOUPDATER", "1")
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| unreadable(&error.to_string()))?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reading = thread::spawn(move || {
        let mut output = String::new();
        let _ = (&mut stdout)
            .take(VERSION_BYTES)
            .read_to_string(&mut output);
        output
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|error| unreadable(&error.to_string()))?
        {
            break status;
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err(unreadable("it did not answer in time"));
        }
        thread::sleep(Duration::from_millis(20));
    };
    let output = reading.join().unwrap_or_default();
    if !status.success() {
        return Err(unreadable("it exited with an error"));
    }
    let version = output.split_whitespace().next().unwrap_or_default();
    let numeric = version.split('.').count() == 3
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    if !numeric {
        return Err(unreadable("it printed no version number"));
    }
    Ok(version.to_owned())
}

/// The harness's environment: exactly the envelope's variables. A name the
/// daemon cannot fill refuses the launch rather than being left out.
fn environment(
    service: &ServiceBinding,
    program: &Path,
    home: &Path,
    key: &str,
) -> Result<Vec<(String, String)>, AdmissionError> {
    service
        .environment
        .iter()
        .map(|name| {
            let value = match *name {
                "ANTHROPIC_API_KEY" => key.to_owned(),
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC" | "DISABLE_AUTOUPDATER" => {
                    "1".to_owned()
                }
                "HOME" => text(home)?,
                "PATH" => search_path(program)?,
                other => {
                    return Err(AdmissionError::Setup(anyhow::anyhow!(
                        "the envelope names an environment variable the daemon cannot fill: {other}"
                    )))
                }
            };
            Ok(((*name).to_owned(), value))
        })
        .collect()
}

/// `PATH` for the harness: its own folder, then the system's.
fn search_path(program: &Path) -> Result<String, AdmissionError> {
    match program
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
    {
        Some(folder) => Ok(format!("{}:/usr/bin:/bin", text(folder)?)),
        None => Ok("/usr/bin:/bin".to_owned()),
    }
}

/// Refuses a project folder that is the filesystem root, the owner's home
/// or a folder holding it, after links and `..` are resolved. A folder that
/// cannot be resolved is left to the reader, which refuses it.
fn supported_project(project: &Path, owner_home: Option<&Path>) -> Result<(), AdmissionError> {
    let Ok(project) = fs::canonicalize(project) else {
        return Ok(());
    };
    let unsupported = project.parent().is_none()
        || owner_home
            .and_then(|home| fs::canonicalize(home).ok())
            .is_some_and(|home| home.starts_with(&project));
    if unsupported {
        return Err(AdmissionError::ProjectUnsupported(project));
    }
    Ok(())
}

fn text(path: &Path) -> Result<String, AdmissionError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| AdmissionError::Setup(anyhow::anyhow!("{} is not UTF-8", path.display())))
}

/// A launch's own folder: an empty working folder and a home for the
/// harness, removed whole when the launch ends.
///
/// Its name carries a digest of `COVEN_HOME`, and it holds a marker naming the
/// same home, locked for the folder's life. A folder a crashed daemon left
/// behind is therefore positively identifiable, and its free lock shows that
/// no launch owns it: [`super::launch_reaper`] removes it at the next startup.
pub(crate) struct IsolatedLaunch {
    // Declared first, so it is dropped first: the folder is removed while
    // the marker is still locked.
    root: tempfile::TempDir,
    _marker: fs::File,
}

impl IsolatedLaunch {
    pub(crate) fn create(coven_home: &Path) -> anyhow::Result<Self> {
        Self::create_in(&std::env::temp_dir(), coven_home)
    }

    /// Creates the folder beneath `base`. Because it is removed whole, it may
    /// never sit inside `coven_home`, which holds the owner's state.
    pub(super) fn create_in(base: &Path, coven_home: &Path) -> anyhow::Result<Self> {
        let base = fs::canonicalize(base)?;
        let home = fs::canonicalize(coven_home).unwrap_or_else(|_| coven_home.to_path_buf());
        if base.starts_with(&home) {
            anyhow::bail!(
                "refusing to place a launch folder in {}, which is inside COVEN_HOME",
                base.display()
            );
        }
        let digest = super::launch_reaper::home_digest(coven_home);
        let root = tempfile::Builder::new()
            .prefix(&super::launch_reaper::folder_prefix(&digest))
            .tempdir_in(&base)?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        let marker = super::launch_reaper::mark(root.path(), &digest)?;
        for folder in ["cwd", "home"] {
            DirBuilder::new()
                .mode(0o700)
                .create(root.path().join(folder))?;
        }
        Ok(Self {
            root,
            _marker: marker,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        self.root.path()
    }

    pub(crate) fn cwd(&self) -> PathBuf {
        self.root.path().join("cwd")
    }

    pub(crate) fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    /// Simulates a crash: the folder stays, and its marker lock is released
    /// as a dead process's would be.
    #[cfg(test)]
    pub(crate) fn abandon(self) -> PathBuf {
        let Self { root, _marker } = self;
        drop(_marker);
        root.keep()
    }
}

#[cfg(test)]
pub(super) fn test_checkout(home: &Path, root: &Path) -> crate::projects::ResolvedRoot {
    let conn =
        crate::store::open_store_from_initialized_template(&crate::api::store_path(home)).unwrap();
    crate::projects::create(&conn, "Scoped read checkout", root).unwrap();
    crate::projects::resolve_root(&conn, root).unwrap().unwrap()
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use serde_json::json;

    use super::*;
    use crate::automations::runtime_envelope::{CLAUDE_R0_READ, CLAUDE_R0_SCOPED_READ};
    use crate::automations::scoped_read::service::Open;

    /// A short scratch base: the channel's socket path has to fit in about
    /// 100 bytes.
    fn scratch() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("csa")
            .tempdir_in("/tmp")
            .expect("scratch directory")
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A stand-in harness that prints `version` and records its environment
    /// in its home.
    fn fake_claude(base: &Path, version: &str) -> PathBuf {
        let program = base.join("bin/claude");
        fs::create_dir_all(program.parent().unwrap()).unwrap();
        fs::write(
            &program,
            format!("#!/bin/sh\n/usr/bin/env > \"$HOME/version-env\"\necho '{version}'\n"),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        pin_harness_for_test(&program);
        program
    }

    fn scoped() -> &'static ServiceBinding {
        CLAUDE_R0_SCOPED_READ.service.as_ref().unwrap()
    }

    #[test]
    fn the_version_comes_from_a_scrubbed_run() {
        let scratch = scratch();
        let home = scratch.path().join("home");
        fs::create_dir(&home).unwrap();
        let program = fake_claude(scratch.path(), "2.1.305 (Claude Code)");
        assert_eq!(
            installed_version(&program, &home, VERSION_TIME).unwrap(),
            "2.1.305"
        );
        let seen = fs::read_to_string(home.join("version-env")).unwrap();
        let mut names: Vec<&str> = seen
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name))
            .filter(|name| *name != "PWD" && *name != "SHLVL" && *name != "_")
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["DISABLE_AUTOUPDATER", "HOME", "PATH"], "{seen}");

        for output in ["Claude Code", "", "2.1 (Claude Code)", "v2.1.305", "2.1.x"] {
            let program = fake_claude(scratch.path(), output);
            assert!(
                matches!(
                    installed_version(&program, &home, VERSION_TIME),
                    Err(AdmissionError::VersionUnreadable(_))
                ),
                "{output:?}"
            );
        }
    }

    #[test]
    fn a_harness_that_does_not_answer_is_unreadable() {
        let scratch = scratch();
        let program = scratch.path().join("slow");
        fs::write(&program, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let started = Instant::now();
        assert!(matches!(
            installed_version(&program, scratch.path(), Duration::from_millis(200)),
            Err(AdmissionError::VersionUnreadable(_))
        ));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_environment_is_exactly_the_envelopes() {
        let program = Path::new("/opt/claude/bin/claude");
        let home = Path::new("/tmp/launch/home");
        let variables = environment(scoped(), program, home, "sk-ant-test").unwrap();
        let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, scoped().environment);
        let value = |name: &str| {
            variables
                .iter()
                .find(|(each, _)| each == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(value("ANTHROPIC_API_KEY"), Some("sk-ant-test"));
        assert_eq!(value("HOME"), Some("/tmp/launch/home"));
        assert_eq!(value("PATH"), Some("/opt/claude/bin:/usr/bin:/bin"));
        assert_eq!(value("DISABLE_AUTOUPDATER"), Some("1"));
        assert_eq!(value("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"), Some("1"));

        let widened = ServiceBinding {
            environment: &["HOME", "ANTHROPIC_BASE_URL"],
            ..*scoped()
        };
        assert!(environment(&widened, program, home, "sk-ant-test").is_err());
    }

    #[test]
    fn a_launch_folder_is_private_removed_whole_and_never_in_coven_home() {
        let scratch = scratch();
        let coven_home = scratch.path().join("coven");
        fs::create_dir(&coven_home).unwrap();
        let launch = IsolatedLaunch::create_in(scratch.path(), &coven_home).unwrap();
        let root = launch.root().to_path_buf();
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&launch.cwd()), 0o700);
        assert_eq!(mode(&launch.home()), 0o700);
        assert_eq!(fs::read_dir(launch.cwd()).unwrap().count(), 0);
        fs::create_dir_all(launch.home().join(".claude/projects")).unwrap();
        fs::write(launch.home().join(".claude.json"), "{}").unwrap();
        drop(launch);
        assert!(!root.exists());
        assert!(coven_home.is_dir());

        let inside = coven_home.join("tmp");
        fs::create_dir(&inside).unwrap();
        assert!(IsolatedLaunch::create_in(&inside, &coven_home).is_err());
        assert_eq!(fs::read_dir(&inside).unwrap().count(), 0);
    }

    #[test]
    fn the_owners_harness_folders_and_coven_home_are_protected() {
        let paths = protected_paths(
            Path::new("/srv/owner/.coven"),
            Some(Path::new("/srv/owner")),
            Path::new("/tmp/coven-launch-1"),
        );
        for expected in [
            "/srv/owner/.coven",
            "/tmp/coven-launch-1",
            "/srv/owner/.claude",
            "/srv/owner/.claude.json",
            "/srv/owner/.codex",
            "/srv/owner/.ssh",
        ] {
            assert!(paths.contains(&PathBuf::from(expected)), "{expected}");
        }
    }

    /// A scratch Coven home with a saved key, a project with a granted note,
    /// and a stand-in harness reporting `version`.
    struct Setup {
        scratch: tempfile::TempDir,
        coven_home: PathBuf,
        project: PathBuf,
        program: PathBuf,
        checkout: crate::projects::ResolvedRoot,
    }

    impl Setup {
        fn new(version: &str) -> Self {
            let scratch = scratch();
            let base = scratch.path();
            let (coven_home, project) = (base.join("coven"), base.join("project"));
            fs::create_dir_all(&coven_home).unwrap();
            fs::create_dir_all(project.join("notes")).unwrap();
            fs::write(project.join("notes/today.md"), "granted notes").unwrap();
            credential::store(&coven_home, "sk-ant-test-capture-only").unwrap();
            let program = fake_claude(base, version);
            let checkout = test_checkout(&coven_home, &project);
            Self {
                checkout,
                scratch,
                coven_home,
                project,
                program,
            }
        }

        fn request<'a>(
            &'a self,
            envelope: &'static RuntimeEnvelope,
            scopes: &'a [Value],
        ) -> Request<'a> {
            Request {
                coven_home: &self.coven_home,
                envelope,
                program: &self.program,
                relay: Path::new("/usr/local/bin/coven"),
                scopes,
                project: &self.project,
                checkout: &self.checkout,
                owner_home: None,
                deadline: None,
            }
        }
    }

    fn note_scope() -> Vec<Value> {
        vec![
            json!({"kind": "filesystem", "root": "project", "path": "notes/today.md", "access": "read", "recursive": false}),
        ]
    }

    /// A replacement can report the admitted version and still be a
    /// different binary. It must not run even to answer `--version`.
    fn replace_harness(setup: &Setup) -> PathBuf {
        let marker = setup.scratch.path().join("replacement-ran");
        fs::write(
            &setup.program,
            format!(
                "#!/bin/sh\nprintf started > '{}'\necho '2.1.305 (Claude Code)'\n",
                marker.display()
            ),
        )
        .unwrap();
        marker
    }

    #[test]
    fn preflight_refuses_changed_binary_bytes_before_executing_them() {
        let setup = Setup::new("2.1.305 (Claude Code)");
        preflight(&setup.coven_home, &CLAUDE_R0_SCOPED_READ, &setup.program)
            .expect("the original harness is admitted");
        let marker = replace_harness(&setup);
        let error = preflight(&setup.coven_home, &CLAUDE_R0_SCOPED_READ, &setup.program)
            .expect_err("the same reported version cannot admit different bytes");
        assert!(
            matches!(error, AdmissionError::BinaryNotAdmitted { .. }),
            "{error}"
        );
        assert!(!marker.exists(), "a mismatched binary never executes");
    }

    #[test]
    fn prepare_rechecks_binary_bytes_after_preflight() {
        let setup = Setup::new("2.1.305 (Claude Code)");
        preflight(&setup.coven_home, &CLAUDE_R0_SCOPED_READ, &setup.program)
            .expect("the original harness is admitted");
        let marker = replace_harness(&setup);
        let result = prepare(
            setup.request(&CLAUDE_R0_SCOPED_READ, &note_scope()),
            Box::new(Open),
        );
        assert!(!marker.exists(), "a mismatched binary never executes");
        let error = result
            .err()
            .expect("a replacement after preflight is refused");
        assert!(
            matches!(error, AdmissionError::BinaryNotAdmitted { .. }),
            "{error}"
        );
        assert!(
            !setup.coven_home.join("runtime/scoped-read").exists(),
            "a mismatched binary opens no channel"
        );
    }

    #[test]
    fn binary_admission_resolves_links_and_refuses_unreadable_targets() {
        let setup = Setup::new("2.1.305 (Claude Code)");
        let link = setup.scratch.path().join("claude-link");
        std::os::unix::fs::symlink(&setup.program, &link).unwrap();
        assert_eq!(
            admitted_binary(&link).unwrap(),
            fs::canonicalize(&setup.program).unwrap()
        );
        let replacement = setup.scratch.path().join("unadmitted-claude");
        fs::write(&replacement, "#!/bin/sh\necho '2.1.305 (Claude Code)'\n").unwrap();
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&replacement, &link).unwrap();
        assert!(matches!(
            admitted_binary(&link),
            Err(AdmissionError::BinaryNotAdmitted { .. })
        ));
        for path in [
            setup.scratch.path().join("missing"),
            setup.scratch.path().to_path_buf(),
        ] {
            assert!(
                matches!(
                    admitted_binary(&path),
                    Err(AdmissionError::BinaryUnreadable(_))
                ),
                "{} cannot be an admitted executable",
                path.display()
            );
        }
    }

    #[test]
    fn an_admitted_launch_is_pointed_at_its_channel() {
        let setup = Setup::new("2.1.305 (Claude Code)");
        let scopes = note_scope();
        let prepared = prepare(
            setup.request(&CLAUDE_R0_SCOPED_READ, &scopes),
            Box::new(Open),
        )
        .unwrap();
        assert_eq!(prepared.version, "2.1.305");
        assert_eq!(
            &prepared.args[..CLAUDE_R0_SCOPED_READ.args.len()],
            CLAUDE_R0_SCOPED_READ.args
        );
        let tail = &prepared.args[CLAUDE_R0_SCOPED_READ.args.len()..];
        assert_eq!(tail[0], "--mcp-config");
        let config = PathBuf::from(&tail[1]);
        assert!(config.starts_with(setup.coven_home.join("runtime/scoped-read")));
        assert!(config.is_file());
        assert_eq!(prepared.cwd, prepared.launch_root().join("cwd"));
        assert!(!prepared.launch_root().starts_with(&setup.coven_home));
        let root = prepared.launch_root().to_path_buf();
        assert!(prepared.finish().is_empty());
        assert!(!root.exists(), "the launch folder goes with the launch");
        assert!(!config.exists(), "and so does the channel");
    }

    #[test]
    fn a_launch_is_refused_before_it_starts() {
        let scopes = note_scope();
        let refused = |setup: &Setup, envelope| {
            prepare(setup.request(envelope, &scopes), Box::new(Open))
                .err()
                .expect("refused")
        };
        let setup = Setup::new("2.1.305 (Claude Code)");
        assert!(matches!(
            refused(&setup, &CLAUDE_R0_READ),
            AdmissionError::NotScoped
        ));

        let newer = Setup::new("2.1.306 (Claude Code)");
        let error = refused(&newer, &CLAUDE_R0_SCOPED_READ);
        assert!(matches!(error, AdmissionError::VersionNotAdmitted { .. }));
        assert_eq!(
            error.to_string(),
            "Claude Code 2.1.306 has not been checked for Runtime Authority runs; this Coven admits 2.1.305"
        );

        let keyless = Setup::new("2.1.305 (Claude Code)");
        credential::remove(&keyless.coven_home).unwrap();
        assert!(matches!(
            refused(&keyless, &CLAUDE_R0_SCOPED_READ),
            AdmissionError::KeyMissing
        ));

        // A project inside COVEN_HOME is protected as a whole.
        let inside = Setup::new("2.1.305 (Claude Code)");
        let mut request = inside.request(&CLAUDE_R0_SCOPED_READ, &scopes);
        request.project = request.coven_home;
        assert!(matches!(
            prepare(request, Box::new(Open)),
            Err(AdmissionError::Grant(Refusal::RootProtected))
        ));
        let runtime = inside.coven_home.join("runtime/scoped-read");
        assert!(
            !runtime.exists() || fs::read_dir(&runtime).unwrap().count() == 0,
            "a refused launch leaves no channel"
        );
    }

    /// Machine policy for the harness refuses admission, at preflight and at
    /// prepare, before anything is created; its absence admits (#1608).
    #[test]
    fn machine_policy_for_the_harness_refuses_the_launch() {
        let scopes = note_scope();
        let setup = Setup::new("2.1.305 (Claude Code)");
        let base = setup.scratch.path().to_path_buf();
        let folder = base.join("ClaudeCode");
        let plist = base.join("com.anthropic.claudecode.plist");
        let preferences = base.join("Managed Preferences");
        let policy = || {
            (
                vec![folder.clone(), plist.clone()],
                Some(preferences.clone()),
            )
        };
        let refused_with = |expected: &Path| {
            let (paths, users) = policy();
            set_machine_policy_for_test(paths, users);
            let error = prepare(
                setup.request(&CLAUDE_R0_SCOPED_READ, &scopes),
                Box::new(Open),
            )
            .err()
            .expect("refused");
            assert!(
                matches!(&error, AdmissionError::MachinePolicy(path) if path == expected),
                "{error}"
            );
            assert!(error.to_string().contains("machine policy"), "{error}");
            assert!(matches!(
                preflight(&setup.coven_home, &CLAUDE_R0_SCOPED_READ, &setup.program),
                Err(AdmissionError::MachinePolicy(_))
            ));
            let runtime = setup.coven_home.join("runtime/scoped-read");
            assert!(
                !runtime.exists() || fs::read_dir(&runtime).unwrap().count() == 0,
                "a refused launch leaves no channel"
            );
        };

        // None of it exists: admitted.
        let (paths, users) = policy();
        set_machine_policy_for_test(paths, users);
        prepare(
            setup.request(&CLAUDE_R0_SCOPED_READ, &scopes),
            Box::new(Open),
        )
        .expect("no machine policy admits")
        .finish();
        preflight(&setup.coven_home, &CLAUDE_R0_SCOPED_READ, &setup.program)
            .expect("no machine policy passes preflight");

        // An empty managed preferences folder holds no policy.
        fs::create_dir_all(preferences.join("someone")).unwrap();
        let (paths, users) = policy();
        set_machine_policy_for_test(paths, users);
        prepare(
            setup.request(&CLAUDE_R0_SCOPED_READ, &scopes),
            Box::new(Open),
        )
        .expect("other users' preferences hold no policy")
        .finish();

        // A per-user managed preferences domain.
        let domain = preferences.join("someone/com.anthropic.claudecode.plist");
        fs::write(&domain, "").unwrap();
        refused_with(&domain);
        fs::remove_file(&domain).unwrap();

        // The device-level domain, even as a dangling link.
        std::os::unix::fs::symlink(base.join("missing"), &plist).unwrap();
        refused_with(&plist);
        fs::remove_file(&plist).unwrap();

        // The policy folder, empty or not.
        fs::create_dir(&folder).unwrap();
        refused_with(&folder);

        // A path that cannot be inspected counts as present.
        fs::remove_dir(&folder).unwrap();
        let locked = base.join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        set_machine_policy_for_test(vec![locked.join("ClaudeCode")], None);
        let unreadable = prepare(
            setup.request(&CLAUDE_R0_SCOPED_READ, &scopes),
            Box::new(Open),
        );
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            matches!(unreadable, Err(AdmissionError::MachinePolicy(_))),
            "an uninspectable policy path refuses"
        );
    }

    #[test]
    fn unrelated_global_managed_preferences_are_not_harness_policy() {
        let scratch = scratch();
        let preferences = scratch.path().join("Managed Preferences");
        fs::create_dir(&preferences).unwrap();
        let unrelated = preferences.join("com.apple.unrelated.plist");
        fs::write(&unrelated, "unrelated policy").unwrap();
        std::os::unix::fs::symlink(&unrelated, preferences.join("another.plist")).unwrap();
        set_machine_policy_for_test(Vec::new(), Some(preferences.clone()));
        assert_eq!(machine_policy(), None, "only per-user folders are scanned");

        // Following a per-user folder link must still find actual policy.
        let user = scratch.path().join("user");
        fs::create_dir(&user).unwrap();
        fs::write(user.join("com.anthropic.claudecode.plist"), "policy").unwrap();
        std::os::unix::fs::symlink(&user, preferences.join("owner")).unwrap();
        assert_eq!(
            machine_policy(),
            Some(preferences.join("owner/com.anthropic.claudecode.plist"))
        );
    }

    /// This machine's own policy paths are the ones Claude Code 2.1.305
    /// reads.
    #[test]
    fn the_machine_policy_paths_are_the_harnesses() {
        let (paths, preferences) = machine_policy_paths();
        let paths: Vec<String> = paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                paths,
                [
                    "/Library/Application Support/ClaudeCode",
                    "/Library/Managed Preferences/com.anthropic.claudecode.plist"
                ]
            );
            assert_eq!(
                preferences,
                Some(PathBuf::from("/Library/Managed Preferences"))
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(paths, ["/etc/claude-code"]);
            assert_eq!(preferences, None);
        }
    }

    /// A project folder that is the filesystem root, the owner's home, or a
    /// folder holding the owner's home is not a project: a grant over it
    /// reaches other users' homes and the system (#1608).
    #[test]
    fn a_project_folder_that_holds_the_owners_home_is_refused() {
        let scopes = note_scope();
        let setup = Setup::new("2.1.305 (Claude Code)");
        let base = setup.scratch.path().to_path_buf();
        let owner = base.join("users/owner");
        fs::create_dir_all(owner.join("work/notes")).unwrap();
        fs::write(owner.join("work/notes/today.md"), "granted notes").unwrap();
        let work = test_checkout(&setup.coven_home, &owner.join("work"));
        let attempt = |project: &Path, checkout| {
            let mut request = setup.request(&CLAUDE_R0_SCOPED_READ, &scopes);
            request.project = project;
            request.checkout = checkout;
            request.owner_home = Some(&owner);
            prepare(request, Box::new(Open))
        };
        for project in [
            Path::new("/"),
            owner.as_path(),
            &base.join("users"),
            &owner.join("work/.."),
        ] {
            match attempt(project, &setup.checkout) {
                Err(AdmissionError::ProjectUnsupported(_)) => {}
                other => panic!("{} was {:?}", project.display(), other.map(|_| ())),
            }
        }
        // A folder beneath the home is a project, under its own enrollment.
        attempt(&owner.join("work"), &work)
            .expect("a folder in the home")
            .finish();
        // So is a folder outside it.
        attempt(&setup.project, &setup.checkout)
            .expect("a folder elsewhere")
            .finish();
        let error = attempt(&owner, &setup.checkout).err().unwrap();
        assert!(
            error.to_string().contains("not a project folder"),
            "{error}"
        );
    }
}
