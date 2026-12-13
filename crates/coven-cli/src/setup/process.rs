use std::ffi::OsString;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
#[cfg(test)]
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Serializes process creation in test builds (coven#1843).
///
/// On macOS, std makes each pipe with `pipe()` and sets close-on-exec in a
/// second call, and `posix_spawn` runs without `POSIX_SPAWN_CLOEXEC_DEFAULT`.
/// A spawn on another test thread can land between the two calls and inherit
/// that pipe end. A leaked write end delays the owner's EOF until the
/// inheriting process exits. `tests/setup_cli.rs` compiles this module into
/// its binary and routes its own launches through [`spawn_serialized`], so
/// setup's launches and the test's launches share one lock. Release builds
/// spawn directly.
#[cfg(test)]
static TEST_SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// `command.spawn()`, holding the test-build spawn lock across the call only.
pub(crate) fn spawn_serialized(command: &mut Command) -> io::Result<Child> {
    #[cfg(test)]
    let _spawning = TEST_SPAWN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    command.spawn()
}

/// Run a launch that does not go through [`Command::spawn`] under the same
/// test-build spawn lock. A PTY pair is opened first and marked close-on-exec
/// in later calls, so a child spawned on another thread in between inherits
/// both ends unless opening the pair and spawning into it hold the lock
/// (#1843).
#[cfg(test)]
#[allow(dead_code)] // Used by tests/setup_cli.rs, which compiles this module.
pub(crate) fn launch_serialized<T>(launch: impl FnOnce() -> T) -> T {
    let _spawning = TEST_SPAWN_LOCK
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    launch()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LaunchRequest {
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    pub current_dir: Option<PathBuf>,
    pub env_overrides: Vec<(OsString, Option<OsString>)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessExit {
    Exited(i32),
    Signalled,
}

pub trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&self, duration: Duration);
}

#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.origin.elapsed()
    }

    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

pub trait RunningProcess {
    fn try_wait(&mut self) -> io::Result<Option<ProcessExit>>;
    fn terminate_tree(&mut self) -> io::Result<()>;
    fn wait(&mut self) -> io::Result<ProcessExit>;
}

pub trait ProcessLauncher {
    fn launch(&mut self, request: &LaunchRequest) -> io::Result<Box<dyn RunningProcess>>;
}

pub struct SystemProcessLauncher;

impl ProcessLauncher for SystemProcessLauncher {
    fn launch(&mut self, request: &LaunchRequest) -> io::Result<Box<dyn RunningProcess>> {
        let mut command = Command::new(&request.executable);
        command
            .args(&request.args)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        apply_launch_context(&mut command, request);
        #[cfg(unix)]
        let handoff = foreground::Handoff::prepare();
        #[cfg(unix)]
        if let Some(handoff) = &handoff {
            handoff.claim_in_child(&mut command);
        }
        let process = spawn_managed(&mut command)?;
        #[cfg(unix)]
        let process = {
            let mut process = process;
            if let Some(handoff) = handoff {
                handoff.give_to(process.process_group);
                process.foreground = Some(handoff);
            }
            process
        };
        Ok(Box::new(process))
    }
}

pub fn probe_version(
    request: &LaunchRequest,
    provider: super::ProviderId,
    timeout: Duration,
) -> io::Result<Option<String>> {
    let mut command = Command::new(&request.executable);
    command
        .args(&request.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    apply_launch_context(&mut command, request);
    // A probe can run beside other daemon launches. Keep their descriptors
    // out of the child without changing the probe's managed process group.
    crate::child_descriptors::seal_inherited_descriptors(&mut command);
    let mut process = spawn_managed(&mut command)?;
    let stdout = process
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("version probe stdout was not piped"))?;
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = stdout.take(4097).read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });

    let deadline = Instant::now() + timeout;
    let exit = loop {
        if let Some(exit) = process.try_wait()? {
            break exit;
        }
        if Instant::now() >= deadline {
            process.terminate_tree()?;
            let _ = process.wait()?;
            return Ok(None);
        }
        thread::sleep(POLL_INTERVAL);
    };
    let output = match receiver.recv_timeout(Duration::from_millis(100)) {
        Ok(output) => output?,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            process.terminate_tree()?;
            receiver
                .recv_timeout(Duration::from_millis(150))
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "version probe output timed out")
                })??
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(io::Error::other("version probe output reader stopped"));
        }
    };
    process.terminate_tree()?;
    let _ = process.wait()?;
    if exit != ProcessExit::Exited(0) {
        return Ok(None);
    }
    Ok(extract_version(
        &String::from_utf8_lossy(&output),
        Some(provider.as_str()),
    ))
}

fn apply_launch_context(command: &mut Command, request: &LaunchRequest) {
    if let Some(current_dir) = request.current_dir.as_deref() {
        command.current_dir(current_dir);
    }
    for (name, value) in &request.env_overrides {
        match value {
            Some(value) => {
                command.env(name, value);
            }
            None => {
                command.env_remove(name);
            }
        }
    }
}

fn extract_version(output: &str, expected_program: Option<&str>) -> Option<String> {
    let tokens = output
        .split_whitespace()
        .map(|raw| {
            let normalized = raw.trim_matches(|character: char| {
                !character.is_ascii_alphanumeric() && !matches!(character, '.' | '_' | '+' | '-')
            });
            // '.' has to survive the trim above because versions are full of
            // them, which leaves a sentence-ending period attached: GitHub
            // Copilot CLI prints "GitHub Copilot CLI 1.0.81." and the trailing
            // dot made valid_version see an empty final component, so no
            // version was extracted at all. A version never legitimately ends
            // in '.', so strip it here rather than loosening validation.
            let normalized = normalized.trim_end_matches('.');
            (raw, normalized)
        })
        .collect::<Vec<_>>();
    let candidates = tokens
        .iter()
        .enumerate()
        .filter(|(_, (_, normalized))| valid_version(normalized))
        .collect::<Vec<_>>();
    let labeled = candidates
        .iter()
        .copied()
        .filter(|(index, _)| {
            index
                .checked_sub(1)
                .and_then(|previous| tokens.get(previous))
                .is_some_and(|(_, normalized)| normalized.eq_ignore_ascii_case("version"))
        })
        .collect::<Vec<_>>();
    if let [(_, (_, normalized))] = labeled.as_slice() {
        return Some((*normalized).to_owned());
    }
    let [(_, (_, normalized))] = candidates.as_slice() else {
        return None;
    };
    if tokens.len() == 1 {
        return Some((*normalized).to_owned());
    }
    let expected_program = expected_program?.to_ascii_lowercase();
    if tokens.iter().any(|(_, marker)| {
        let marker = marker.to_ascii_lowercase();
        marker == expected_program
            || marker
                .strip_prefix(&expected_program)
                .is_some_and(|suffix| suffix.starts_with('-') || suffix.starts_with('_'))
    }) {
        Some((*normalized).to_owned())
    } else {
        None
    }
}

pub(crate) fn valid_version(value: &str) -> bool {
    if value.is_empty() || value.len() > 128 {
        return false;
    }
    let value = value
        .strip_prefix('v')
        .or_else(|| value.strip_prefix('V'))
        .unwrap_or(value);
    let suffix_start = value
        .bytes()
        .position(|byte| matches!(byte, b'-' | b'+'))
        .unwrap_or(value.len());
    let (core, suffix) = value.split_at(suffix_start);
    let mut component_count = 0;
    for component in core.split('.') {
        if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        component_count += 1;
    }
    component_count >= 2
        && (suffix.is_empty()
            || (suffix.len() > 1
                && suffix.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'+' | b'-')
                })))
}

pub(crate) enum BoundedProcessResult {
    Exited(ProcessExit),
    TimedOut,
}

pub(crate) fn wait_bounded(
    process: &mut dyn RunningProcess,
    clock: &dyn Clock,
    timeout: Duration,
) -> io::Result<BoundedProcessResult> {
    let deadline = clock.now().saturating_add(timeout);
    loop {
        if let Some(exit) = process.try_wait()? {
            process.terminate_tree()?;
            let _ = process.wait()?;
            return Ok(BoundedProcessResult::Exited(exit));
        }
        let now = clock.now();
        if now >= deadline {
            process.terminate_tree()?;
            let _ = process.wait()?;
            return Ok(BoundedProcessResult::TimedOut);
        }
        clock.sleep(POLL_INTERVAL.min(deadline.saturating_sub(now)));
    }
}

struct SystemRunningProcess {
    child: Child,
    #[cfg(unix)]
    process_group: libc::pid_t,
    #[cfg(unix)]
    foreground: Option<foreground::Handoff>,
    #[cfg(windows)]
    job: windows_job::Job,
}

impl SystemRunningProcess {
    fn return_terminal(&mut self) {
        #[cfg(unix)]
        if let Some(mut handoff) = self.foreground.take() {
            handoff.restore();
        }
    }
}

fn spawn_managed(command: &mut Command) -> io::Result<SystemRunningProcess> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;

        command.creation_flags(CREATE_SUSPENDED);
    }

    let child = spawn_serialized(command)?;

    #[cfg(windows)]
    let (child, job) = {
        let mut child = child;
        let job = match windows_job::assign_kill_on_close_job(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        if !windows_job::resume_suspended_child(&child) {
            let _ = job.terminate();
            let _ = child.kill();
            return Err(io::Error::other("could not resume managed Windows process"));
        }
        (child, job)
    };

    Ok(SystemRunningProcess {
        #[cfg(unix)]
        process_group: child.id() as libc::pid_t,
        #[cfg(unix)]
        foreground: None,
        child,
        #[cfg(windows)]
        job,
    })
}

impl Drop for SystemRunningProcess {
    fn drop(&mut self) {
        let _ = terminate_system_tree(self);
        let _ = self.child.try_wait();
        self.return_terminal();
    }
}

impl RunningProcess for SystemRunningProcess {
    fn try_wait(&mut self) -> io::Result<Option<ProcessExit>> {
        self.child
            .try_wait()
            .map(|status| status.map(classify_exit))
    }

    fn terminate_tree(&mut self) -> io::Result<()> {
        terminate_system_tree(self)
    }

    fn wait(&mut self) -> io::Result<ProcessExit> {
        let exit = self.child.wait();
        self.return_terminal();
        exit.map(classify_exit)
    }
}

#[cfg(unix)]
fn terminate_system_tree(process: &mut SystemRunningProcess) -> io::Result<()> {
    // macOS reports EPERM for a group containing only zombies. Let the
    // existing grace period reap our child and observe the group disappear;
    // retain the error if the group is still inaccessible at escalation.
    let term_error = match signal_process_group(process.process_group, libc::SIGTERM) {
        Ok(()) => None,
        Err(error) if error.raw_os_error() == Some(libc::EPERM) => Some(error),
        Err(error) => return Err(error),
    };
    let deadline = Instant::now() + Duration::from_millis(250);
    while process_group_is_alive(process.process_group) && Instant::now() < deadline {
        let _ = process.child.try_wait();
        std::thread::sleep(POLL_INTERVAL);
    }
    if process_group_is_alive(process.process_group) {
        match signal_process_group(process.process_group, libc::SIGKILL) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                if let Some(term_error) = term_error {
                    return Err(term_error);
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn terminate_system_tree(process: &mut SystemRunningProcess) -> io::Result<()> {
    process.job.terminate()
}

#[cfg(not(any(unix, windows)))]
fn terminate_system_tree(process: &mut SystemRunningProcess) -> io::Result<()> {
    process.child.kill()
}

fn classify_exit(status: ExitStatus) -> ProcessExit {
    match status.code() {
        Some(code) => ProcessExit::Exited(code),
        None => ProcessExit::Signalled,
    }
}

#[cfg(unix)]
fn signal_process_group(process_group: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    let result = unsafe { libc::kill(-process_group, signal) };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        #[cfg(test)]
        {
            eprintln!(
                "setup fixture signal failure: group={process_group} signal={signal} kind={:?} os_code={:?}",
                error.kind(),
                error.raw_os_error()
            );
        }
        Err(error)
    }
}

#[cfg(unix)]
fn process_group_is_alive(process_group: libc::pid_t) -> bool {
    let result = unsafe { libc::kill(-process_group, 0) };
    result == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Terminal ownership for a provider that was promised direct terminal access.
///
/// The provider runs in its own process group so a timeout can stop everything
/// it started, but only the terminal's foreground group may change terminal
/// modes or read input. A background group is stopped by SIGTTOU or SIGTTIN the
/// moment it tries, which is how `coven setup` hung right after consent (#1370):
/// interactive logins switch the terminal into raw mode before printing
/// anything. While the provider runs its group owns the foreground; afterwards
/// Coven takes the foreground back and restores the modes it had, so a login
/// that dies in raw mode does not leave the terminal unusable.
#[cfg(unix)]
mod foreground {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    pub(super) struct Handoff {
        terminal: libc::c_int,
        coven_group: libc::pid_t,
        modes: Option<libc::termios>,
    }

    impl Handoff {
        /// Only when Coven itself owns the terminal is there anything to hand
        /// over; a background Coven, or one without a terminal, changes nothing.
        pub(super) fn prepare() -> Option<Self> {
            let terminal = libc::STDIN_FILENO;
            // SAFETY: plain queries on the process's own stdin descriptor.
            unsafe {
                if libc::isatty(terminal) != 1 {
                    return None;
                }
                let coven_group = libc::getpgrp();
                if libc::tcgetpgrp(terminal) != coven_group {
                    return None;
                }
                let mut modes: libc::termios = std::mem::zeroed();
                let modes = (libc::tcgetattr(terminal, &mut modes) == 0).then_some(modes);
                Some(Self {
                    terminal,
                    coven_group,
                    modes,
                })
            }
        }

        /// The child takes the foreground itself between fork and exec, so the
        /// provider owns the terminal before its first instruction runs. The
        /// parent repeats it in `give_to`; whichever runs first wins the race.
        pub(super) fn claim_in_child(&self, command: &mut Command) {
            let terminal = self.terminal;
            // SAFETY: the hook runs after fork in the child and only calls
            // async-signal-safe functions (getpid, pthread_sigmask, tcsetpgrp).
            unsafe {
                command.pre_exec(move || {
                    set_foreground(terminal, libc::getpid());
                    Ok(())
                });
            }
        }

        pub(super) fn give_to(&self, group: libc::pid_t) {
            set_foreground(self.terminal, group);
            // A provider that touched the terminal before either side moved
            // the foreground is already stopped; continuing its group is a
            // no-op otherwise.
            // SAFETY: signals only the provider's own process group.
            unsafe {
                libc::kill(-group, libc::SIGCONT);
            }
        }

        pub(super) fn restore(&mut self) {
            set_foreground(self.terminal, self.coven_group);
            if let Some(modes) = self.modes.take() {
                // SAFETY: restores the attributes read from the same descriptor.
                unsafe {
                    libc::tcsetattr(self.terminal, libc::TCSADRAIN, &modes);
                }
            }
        }
    }

    /// `tcsetpgrp` from a background group raises SIGTTOU unless the caller
    /// blocks it, which is exactly the state Coven is in when it takes the
    /// terminal back.
    fn set_foreground(terminal: libc::c_int, group: libc::pid_t) {
        // SAFETY: the signal mask change is reverted before returning, and
        // every call here is async-signal-safe for use from `pre_exec`.
        unsafe {
            let mut blocked: libc::sigset_t = std::mem::zeroed();
            let mut previous: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut blocked);
            libc::sigaddset(&mut blocked, libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, &blocked, &mut previous);
            // A group that already exited cannot take the terminal; there is
            // nothing to hand over then, so the result is not an error.
            libc::tcsetpgrp(terminal, group);
            libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
        }
    }
}

#[cfg(windows)]
mod windows_job {
    use std::io;
    use std::mem::{size_of, zeroed};
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::{
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        },
        Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME},
    };

    pub(super) struct Job(HANDLE);

    impl Job {
        pub(super) fn terminate(&self) -> io::Result<()> {
            let result = unsafe { TerminateJobObject(self.0, 1) };
            if result == 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub(super) fn assign_kill_on_close_job(child: &Child) -> io::Result<Job> {
        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(handle);
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        let assigned = unsafe { AssignProcessToJobObject(job.0, child.as_raw_handle() as HANDLE) };
        if assigned == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    pub(super) fn resume_suspended_child(child: &Child) -> bool {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut thread_ids = Vec::new();
        let mut has_entry = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        let mut enumeration_complete = false;
        while has_entry {
            if entry.th32OwnerProcessID == child.id() {
                thread_ids.push(entry.th32ThreadID);
            }
            has_entry = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
            if !has_entry {
                enumeration_complete = unsafe { GetLastError() } == ERROR_NO_MORE_FILES;
            }
        }
        unsafe { CloseHandle(snapshot) };

        if !enumeration_complete {
            return false;
        }
        let [thread_id] = thread_ids.as_slice() else {
            return false;
        };
        let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, *thread_id) };
        if thread.is_null() {
            return false;
        }
        let previous_suspend_count = unsafe { ResumeThread(thread) };
        unsafe { CloseHandle(thread) };
        previous_suspend_count == 1
    }
}

#[cfg(test)]
mod version_extraction_tests {
    use super::*;

    #[test]
    fn numeric_managed_installation_banner_uses_provider_identity() {
        assert_eq!(
            extract_version("2.1.258 (Claude Code)", Some("claude")),
            Some("2.1.258".to_owned())
        );
    }

    #[test]
    fn copilot_version_output_with_a_trailing_period_is_extracted() {
        // GitHub Copilot CLI ends its version line with a sentence period:
        //   GitHub Copilot CLI 1.0.81.
        // A trailing '.' is punctuation, never part of a version, but the token
        // normalizer keeps '.' because versions contain them. That left
        // "1.0.81." which valid_version rejects (an empty final component), so
        // no version was extracted and `coven setup copilot --report-json`
        // failed privacy validation with no report written.
        assert_eq!(
            extract_version(
                "GitHub Copilot CLI 1.0.81.\nRun 'copilot update' to check for updates.",
                Some("copilot")
            ),
            Some("1.0.81".to_string())
        );
    }

    #[test]
    fn versions_without_trailing_punctuation_still_extract() {
        assert_eq!(
            extract_version("OpenAI Codex v0.145.0", Some("codex")),
            Some("v0.145.0".to_string())
        );
        assert_eq!(
            extract_version("2.1.220 (Claude Code)", Some("claude")),
            Some("2.1.220".to_string())
        );
    }

    #[test]
    fn ambiguous_unlabeled_versions_are_rejected() {
        assert_eq!(
            extract_version("runtime 1.2.3 protocol 4.5.6", Some("claude")),
            None
        );
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_cleanup_tests {
    use super::*;

    fn observe_exit(child: &Child) {
        // WNOWAIT observes completion without reaping. This deterministically
        // retains the all-zombie group that macOS reports as EPERM to killpg.
        // SAFETY: waitid initializes this output structure before it is read.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        loop {
            // SAFETY: our live child id and valid output pointer are supplied;
            // WNOWAIT leaves ownership and reaping with the caller.
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if result == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted, "waitid: {error}");
        }
    }

    #[test]
    fn cleanup_retains_permission_error_while_a_second_zombie_survives_escalation() {
        use std::os::unix::process::CommandExt;

        // Keep the group leader alive until its peer joins. The test owns both
        // children, so setup can reap only the leader during the 250 ms grace.
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "read line || exit 0"])
            .stdin(Stdio::piped());
        let mut leader = spawn_managed(&mut command).expect("spawn group leader");
        let mut peer =
            spawn_serialized(Command::new("/usr/bin/true").process_group(leader.process_group))
                .expect("join fixture group");
        drop(leader.child.stdin.take());
        observe_exit(&leader.child);
        observe_exit(&peer);

        let start = Instant::now();
        let cleanup = leader.terminate_tree();
        let elapsed = start.elapsed();
        // The same unreaped peer is still present after escalation.
        observe_exit(&peer);
        let leader_status = leader.wait();
        let peer_status = peer.wait();
        assert_eq!(leader_status.expect("wait leader"), ProcessExit::Exited(0));
        assert!(peer_status.expect("wait peer").success());
        assert_eq!(
            cleanup
                .expect_err("unreaped peer must preserve EPERM at escalation")
                .raw_os_error(),
            Some(libc::EPERM)
        );
        // Reject returning the initial EPERM before the full grace period.
        assert!(
            elapsed >= Duration::from_millis(250),
            "cleanup gave up after only {elapsed:?}"
        );
        assert!(!process_group_is_alive(leader.process_group));
    }

    #[test]
    fn cleanup_reaps_a_zombie_process_group_before_reporting_permission_denied() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let mut process = spawn_managed(&mut command).expect("spawn fixture");
        observe_exit(&process.child);
        assert_eq!(
            signal_process_group(process.process_group, libc::SIGTERM)
                .expect_err("macOS zombie-only group must reproduce EPERM")
                .raw_os_error(),
            Some(libc::EPERM)
        );
        process
            .terminate_tree()
            .expect("a completed zombie-only group must be reaped, not rejected");
        assert_eq!(
            process.wait().expect("wait fixture"),
            ProcessExit::Exited(0)
        );
    }
}
