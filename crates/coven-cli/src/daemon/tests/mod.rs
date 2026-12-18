mod http_and_sockets;
mod lifecycle_and_shutdown;
mod runtime_and_sessions;
mod startup_and_recovery;
mod windows;

pub(in crate::daemon::tests) use super::*;

#[cfg(unix)]
static DAEMON_TERMINATION_TEST_LOCK: Mutex<()> = Mutex::new(());
#[cfg(unix)]
const MIN_TEST_SOCKET_PATH_MARGIN: usize = 16;

#[cfg(unix)]
fn unix_socket_path_margin(path: &Path) -> usize {
    let capacity = std::mem::size_of::<libc::sockaddr_un>()
        - std::mem::offset_of!(libc::sockaddr_un, sun_path);
    capacity.saturating_sub(path.as_os_str().as_bytes().len() + 1)
}

/// A home under `base` whose `coven.sock` path is exactly `socket_len`
/// bytes, or `None` when `base` is already too long to get there.
#[cfg(unix)]
fn home_with_socket_len(base: &Path, socket_len: usize) -> Option<PathBuf> {
    let fixed = base.as_os_str().as_bytes().len() + "/".len() + "/coven.sock".len();
    let name_len = socket_len.checked_sub(fixed).filter(|len| *len > 0)?;
    Some(base.join("h".repeat(name_len)))
}

#[cfg(unix)]
fn read_bounded_test_request(stream: &mut UnixStream, deadline: Instant) -> Result<String> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1)),
    ))?;
    let mut request = String::new();
    stream.read_to_string(&mut request)?;
    Ok(request)
}

fn test_daemon_status_socket(coven_home: &Path) -> String {
    daemon_startup_status_socket(coven_home).expect("derive test daemon endpoint")
}

#[cfg(windows)]
fn apply_supervised_windows_directory_security(
    path: &Path,
    supervisor_sid: &str,
    staging: bool,
) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let owner = current_windows_user_sid()?;
    let owner_sid = owner.to_sddl_string()?;
    let child_only = if staging {
        format!("(A;OIIO;FA;;;{owner_sid})")
    } else {
        String::new()
    };
    let sddl = format!(
        "O:{owner_sid}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{supervisor_sid})(A;OICI;0x001301bf;;;{owner_sid}){child_only}(A;OICI;RC;;;OW)"
    );
    let encoded: Vec<u16> = sddl.encode_utf16().chain(std::iter::once(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            encoded.as_ptr(),
            1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error()).context("convert restrictive test DACL");
    }
    let _descriptor = WindowsLocalAllocation(descriptor);
    let mut dacl_present = 0;
    let mut dacl = std::ptr::null_mut();
    let mut dacl_defaulted = 0;
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        )
    } == 0
        || dacl_present == 0
        || dacl.is_null()
    {
        anyhow::bail!("restrictive test descriptor had no DACL");
    }
    let mut encoded_path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            encoded_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner.as_ptr(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        anyhow::bail!("apply restrictive test DACL: Windows error {status}");
    }
    Ok(())
}

#[cfg(windows)]
fn set_current_windows_owner(path: &Path) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{
        Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT},
        OWNER_SECURITY_INFORMATION,
    };

    let owner = current_windows_user_sid()?;
    let mut encoded: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            encoded.as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            owner.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        anyhow::bail!("apply current test owner: Windows error {status}");
    }
    Ok(())
}

fn write_test_daemon_status_text(coven_home: &Path, contents: &str) -> Result<()> {
    #[cfg(windows)]
    {
        ensure_private_coven_home(coven_home)?;
        coven_client::write_owner_only_windows_daemon_status(coven_home, contents.as_bytes())
            .map_err(anyhow::Error::new)
    }
    #[cfg(not(windows))]
    {
        std::fs::write(daemon_status_path(coven_home), contents)?;
        Ok(())
    }
}

#[cfg(windows)]
fn write_inherited_windows_status(coven_home: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::{
        Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT},
        OWNER_SECURITY_INFORMATION,
    };

    let status_path = daemon_status_path(coven_home);
    std::fs::write(&status_path, contents)?;
    let owner = current_windows_user_sid()?;
    let mut status_path: Vec<u16> = status_path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            status_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            owner.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        anyhow::bail!("failed to set test daemon status owner: Windows error {status}");
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn targeted_duplicate_scan_still_reports_a_live_matching_process() -> Result<()> {
    const TEST_NAME: &str =
        "daemon::tests::targeted_duplicate_scan_still_reports_a_live_matching_process";
    const CHILD_ENV: &str = "COVEN_TEST_DUPLICATE_SCAN_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        // The stand-in duplicate: stay alive until the parent kills it.
        std::thread::sleep(Duration::from_secs(30));
        return Ok(());
    }

    struct KillOnDrop(std::process::Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let temp_dir = tempfile::tempdir()?;
    let coven_home = temp_dir.path().to_path_buf();
    // Re-run this test binary as the stand-in, with `daemon serve` in its
    // argv (extra --exact filters that match no test) and this home in its
    // environment. It must not be an Apple platform binary such as
    // /bin/sh: macOS withholds their environment from sysinfo whether the
    // scan is targeted or full.
    let child = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", TEST_NAME, "--nocapture", "daemon", "serve"])
        .env(CHILD_ENV, "1")
        .env("COVEN_HOME", &coven_home)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let child = KillOnDrop(child);
    let duplicate_pid = child.0.id();
    let needle = format!("preserved unreachable duplicate daemon pid={duplicate_pid} ");
    let log_path = daemon_recovery_log_path(&coven_home);

    // The scan is a snapshot: retry briefly in case the first one ran
    // before the child had finished exec'ing.
    let give_up = Instant::now() + Duration::from_secs(10);
    loop {
        report_unreachable_duplicate_daemons(
            coven_home.clone(),
            std::process::id(),
            Instant::now() + Duration::from_secs(5),
        );
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        if log.contains(&needle) {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < give_up,
            "the targeted scan never reported live duplicate pid {duplicate_pid}\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct NeverReady;

impl Read for NeverReady {
    fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
        Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))
    }
}

#[cfg(windows)]
fn wait_for_session_status(
    conn: &rusqlite::Connection,
    session_id: &str,
    expected: &str,
    timeout: Duration,
) -> Result<crate::store::SessionRecord> {
    let deadline = Instant::now() + timeout;
    loop {
        let session = crate::store::get_session(conn, session_id)?
            .with_context(|| format!("session {session_id} disappeared during PTY test"))?;
        if session.status == expected {
            return Ok(session);
        }
        if Instant::now() >= deadline {
            anyhow::bail!(
                "session {session_id} stayed {:?}; expected {expected:?}",
                session.status
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn wait_for_session_event(
    conn: &rusqlite::Connection,
    session_id: &str,
    kind: &str,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if crate::store::list_events(conn, session_id)?
            .iter()
            .any(|event| event.kind == kind)
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::bail!("session {session_id} never recorded {kind:?} event");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
fn wait_for_windows_process_exit(pid: u32, timeout: Duration) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject},
    };
    // SAFETY: the checked process handle is closed exactly once.
    unsafe {
        const SYNCHRONIZE_ACCESS: u32 = 0x0010_0000;
        let process = OpenProcess(SYNCHRONIZE_ACCESS, 0, pid);
        if process == 0 as _ {
            return true;
        }
        let milliseconds = timeout.as_millis().min(u32::MAX as u128) as u32;
        let result = WaitForSingleObject(process, milliseconds);
        CloseHandle(process);
        result == WAIT_OBJECT_0
    }
}

#[cfg(unix)]
fn daemon_shutdown_descendant_fixture(
    build_dir: &Path,
    pid_file: &Path,
) -> pty_runner::HarnessCommand {
    pty_runner::HarnessCommand::fixture(
        "/bin/sh",
        vec![
            "-c".to_string(),
            "sleep 120 </dev/null >/dev/null 2>&1 & echo $! > \"$1\"; wait".to_string(),
            "daemon-shutdown-descendant".to_string(),
            pid_file.to_string_lossy().into_owned(),
        ],
        build_dir.to_path_buf(),
    )
}

#[cfg(windows)]
fn daemon_shutdown_descendant_fixture(
    build_dir: &Path,
    pid_file: &Path,
) -> pty_runner::HarnessCommand {
    let probe = pty_runner::windows_console_probe_command(build_dir)
        .expect("compile native Windows process probe");
    pty_runner::HarnessCommand::fixture(
        probe.program().to_string(),
        vec![
            "--spawn-descendant".to_string(),
            pid_file.to_string_lossy().into_owned(),
        ],
        probe.cwd().to_path_buf(),
    )
}

#[cfg(any(unix, windows))]
fn await_daemon_shutdown_descendant_pid(pid_file: &Path) -> Result<u32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Ok(raw) = std::fs::read_to_string(pid_file) {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                return Ok(pid);
            }
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "piped fixture did not publish its descendant pid"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn await_daemon_shutdown_descendant_exit(pid: u32, context: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if result == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "{context} left descendant {pid} running"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(windows)]
fn await_daemon_shutdown_descendant_exit(pid: u32, context: &str) -> Result<()> {
    anyhow::ensure!(
        wait_for_windows_process_exit(pid, Duration::from_secs(10)),
        "{context} left descendant {pid} running"
    );
    Ok(())
}

#[cfg(any(unix, windows))]
fn assert_adopted_publication_precedes_blocked_delivery(stream: bool) -> Result<()> {
    let temp_dir = tempfile::tempdir()?;
    let session_id = if stream {
        "adopted-blocked-stream"
    } else {
        "adopted-blocked-piped"
    };
    let mut row = session_record(session_id);
    row.status = "created".to_string();
    let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
    crate::store::insert_session(&conn, &row)?;
    drop(conn);

    let pid_file = temp_dir.path().join(if stream {
        "blocked-stream.pid"
    } else {
        "blocked-piped.pid"
    });
    let command = if stream {
        daemon_shutdown_descendant_fixture(temp_dir.path(), &pid_file)
    } else {
        pty_runner::piped_prompt_probe_command(
            temp_dir.path(),
            "never-read",
            &pid_file.to_string_lossy(),
            None,
            vec![b'x'; 4 * 1024 * 1024],
        )?
    };
    let launch = crate::api::SessionLaunch {
        stream_text: false,
        id: session_id.to_string(),
        project_root: temp_dir.path().to_string_lossy().into_owned(),
        cwd: temp_dir.path().to_string_lossy().into_owned(),
        harness: if stream { "claude" } else { "codex" }.to_string(),
        model: None,
        launch_mode: if stream {
            crate::harness::HarnessLaunchMode::Stream
        } else {
            crate::harness::HarnessLaunchMode::NonInteractive
        },
        launch_policy: None,
        prompt: if stream {
            "x".repeat(4 * 1024 * 1024)
        } else {
            "piped prompt is carried by the prepared command".to_string()
        },
        title: "blocked adopted ownership publication".to_string(),
        conversation: None,
        conversation_id: None,
        familiar_id: None,
        caller_familiar_id: None,
    };
    let runtime = Arc::new(LiveSessionRuntime::with_coven_home(
        temp_dir.path().to_path_buf(),
    ));
    let callbacks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let callback_count = Arc::clone(&callbacks);
    let callback_home = temp_dir.path().to_path_buf();
    let callback_id = session_id.to_string();
    let (published_tx, published_rx) = std::sync::mpsc::channel();
    let launch_runtime = Arc::clone(&runtime);
    let (launch_tx, launch_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut publish_running = || -> Result<()> {
            callback_count.fetch_add(1, Ordering::SeqCst);
            let conn = crate::store::open_store(&callback_home.join(crate::STORE_FILE_NAME))?;
            let changed = crate::store::update_session_status_if_current(
                &conn,
                &callback_id,
                "created",
                "running",
                None,
                &UtcTime::now().rfc3339_offset(),
            )?;
            anyhow::ensure!(changed, "created row did not publish running");
            let _ = published_tx.send(());
            Ok(())
        };
        let result = launch_runtime.launch_prepared_session(
            &launch,
            None,
            command,
            Some(&mut publish_running),
            false,
            false,
        );
        let _ = launch_tx.send(result);
    });

    let child_pid = await_daemon_shutdown_descendant_pid(&pid_file)?;
    published_rx.recv_timeout(Duration::from_secs(2))?;
    let conn = crate::store::open_store(&temp_dir.path().join(crate::STORE_FILE_NAME))?;
    assert_eq!(
        crate::store::get_session(&conn, session_id)?
            .context("blocked adopted session")?
            .status,
        "running"
    );
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    std::thread::sleep(Duration::from_millis(100));
    assert!(matches!(
        launch_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    let kill = crate::api::handle_request_with_runtime(
        "POST",
        &format!("/sessions/{session_id}/kill"),
        temp_dir.path(),
        None,
        None,
        runtime.as_ref(),
    )?;
    assert_eq!(kill.status, 202, "{}", kill.body);
    let launch_error = launch_rx
        .recv_timeout(Duration::from_secs(2))?
        .expect_err("kill must interrupt blocked initial delivery");
    assert!(
        !launch_error.to_string().is_empty(),
        "blocked launch returned an empty cancellation error"
    );
    assert_eq!(callbacks.load(Ordering::SeqCst), 1);
    assert_eq!(
        crate::store::get_session(&conn, session_id)?
            .context("killed adopted session")?
            .status,
        "killed"
    );
    await_daemon_shutdown_descendant_exit(
        child_pid,
        if stream {
            "blocked adopted stream cancellation"
        } else {
            "blocked adopted piped cancellation"
        },
    )?;
    Ok(())
}

// Setup and result delivery may wait for a contended CI scheduler. This
// hang guard is deliberately separate from the strict two-second kill budget.
const PROMPT_DELIVERY_HANG_GUARD: Duration = Duration::from_secs(30);

fn receive_prompt_delivery_phase<T>(
    receiver: &std::sync::mpsc::Receiver<T>,
    phase: &str,
    timeout: Duration,
) -> Result<T> {
    let started = Instant::now();
    receiver.recv_timeout(timeout).with_context(|| {
        format!(
            "{phase}: elapsed={:?}, budget={timeout:?}",
            started.elapsed()
        )
    })
}

fn receive_prompt_launch_notification(
    notification: &std::sync::mpsc::Receiver<String>,
    response: &std::sync::mpsc::Receiver<Result<crate::api::ApiResponse>>,
    timeout: Duration,
) -> Result<String> {
    receive_prompt_delivery_phase(notification, "runtime launch notification", timeout)
        .with_context(|| {
            let early_response = match response.try_recv() {
                Ok(Ok(response)) => format!("HTTP {}: {}", response.status, response.body),
                Ok(Err(error)) => format!("API error: {error:#}"),
                Err(std::sync::mpsc::TryRecvError::Empty) => "still pending".to_owned(),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    "channel disconnected without a response".to_owned()
                }
            };
            format!("early launch response: {early_response}")
        })
}

#[derive(Clone, Default)]
struct SharedBuffer {
    data: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
}

impl SharedBuffer {
    fn text(&self) -> String {
        String::from_utf8(self.data.lock().unwrap().clone()).unwrap()
    }
}

impl Write for SharedBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.data.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Default)]
struct RecordingKiller {
    killed: std::sync::Arc<std::sync::Mutex<bool>>,
}

impl RuntimeKiller for RecordingKiller {
    fn kill(&mut self) -> Result<()> {
        *self.killed.lock().unwrap() = true;
        Ok(())
    }
}

struct RegistryObservingKiller {
    sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
    killed: Arc<Mutex<bool>>,
    registry_was_unlocked: Arc<Mutex<bool>>,
    fail_message: Option<&'static str>,
}

impl RuntimeKiller for RegistryObservingKiller {
    fn kill(&mut self) -> Result<()> {
        *self.killed.lock().unwrap() = true;
        let unlocked = self
            .sessions
            .upgrade()
            .is_some_and(|sessions| sessions.try_lock().is_ok());
        *self.registry_was_unlocked.lock().unwrap() = unlocked;
        if let Some(message) = self.fail_message {
            anyhow::bail!(message);
        }
        Ok(())
    }
}

struct FailingKiller(&'static str);

impl RuntimeKiller for FailingKiller {
    fn kill(&mut self) -> Result<()> {
        anyhow::bail!(self.0)
    }
}

struct FailingWriter(&'static str);

impl Write for FailingWriter {
    fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, self.0))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn stream_launch_fixture(id: &str, prompt: &str) -> crate::api::SessionLaunch {
    crate::api::SessionLaunch {
        stream_text: false,
        id: id.to_string(),
        project_root: "/private-project-fixture".to_string(),
        cwd: "/private-project-fixture".to_string(),
        harness: "private-harness-fixture".to_string(),
        model: None,
        launch_mode: crate::harness::HarnessLaunchMode::Stream,
        launch_policy: None,
        prompt: prompt.to_string(),
        title: "private-title-fixture".to_string(),
        conversation: None,
        conversation_id: None,
        familiar_id: None,
        caller_familiar_id: None,
    }
}

struct CountingFailingKiller {
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl RuntimeKiller for CountingFailingKiller {
    fn kill(&mut self) -> Result<()> {
        self.attempts.fetch_add(1, Ordering::AcqRel);
        anyhow::bail!("quiescence proof timed out")
    }
}

#[cfg(any(unix, windows))]
struct PromptCancellationApiRuntime {
    inner: LiveSessionRuntime,
    command: Mutex<Option<pty_runner::HarnessCommand>>,
    launched: Mutex<Option<std::sync::mpsc::Sender<String>>>,
    prompt_write_started: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    await_root_exit_before_activate: Option<PathBuf>,
}

#[cfg(any(unix, windows))]
impl SessionRuntime for PromptCancellationApiRuntime {
    fn launch_session(&self, launch: &crate::api::SessionLaunch) -> Result<()> {
        if let Some(sender) = self.launched.lock().unwrap().take() {
            let _ = sender.send(launch.id.clone());
        }
        let command = self
            .command
            .lock()
            .unwrap()
            .take()
            .context("prompt-cancellation fixture command was already consumed")?;
        let (observer, registration) = self.inner.observer_for_session(launch.id.clone());
        let mut piped = pty_runner::spawn_piped_with_observer(&command, Some(observer), false)?;
        if let Some(sender) = self.prompt_write_started.lock().unwrap().take() {
            piped.notify_prompt_write_started_for_test(sender)?;
        }
        if let Some(pid_file) = &self.await_root_exit_before_activate {
            let pid = await_daemon_shutdown_descendant_pid(pid_file)?;
            await_daemon_shutdown_descendant_exit(pid, "successful pre-delivery root exit")?;
        }
        piped.activate(|input, process_tree| {
            self.inner.register_kind_with_registration(
                launch.id.clone(),
                LiveSessionKind::Pty,
                input,
                Box::new(process_tree),
                registration,
            )
        })
    }

    fn send_input(&self, session_id: &str, payload: &Value) -> Result<()> {
        SessionRuntime::send_input(&self.inner, session_id, payload)
    }

    fn kill_session(&self, session_id: &str) -> Result<()> {
        SessionRuntime::kill_session(&self.inner, session_id)
    }

    fn with_session_event_boundary(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
        request_adoption_id: Option<&str>,
        action: &mut dyn FnMut() -> crate::api::SessionEventBoundaryResult,
    ) -> Option<crate::api::SessionEventBoundaryResult> {
        SessionRuntime::with_session_event_boundary(
            &self.inner,
            session_id,
            kind,
            payload,
            request_adoption_id,
            action,
        )
    }

    fn record_session_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Result<()>> {
        SessionRuntime::record_session_event(&self.inner, session_id, kind, payload)
    }

    fn can_record_session_event(
        &self,
        session_id: &str,
        kind: &str,
        payload: &Value,
    ) -> Option<Result<bool>> {
        SessionRuntime::can_record_session_event(&self.inner, session_id, kind, payload)
    }

    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        SessionRuntime::event_writer_health(&self.inner)
    }
}

struct SignalingKiller {
    killed: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl RuntimeKiller for SignalingKiller {
    fn kill(&mut self) -> Result<()> {
        let (lock, cvar) = &*self.killed;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
        Ok(())
    }
}

struct ExitTriggeringKiller {
    on_exit: Option<Box<dyn FnOnce(pty_runner::PtyRunResult) + Send>>,
    started: Arc<(Mutex<bool>, std::sync::Condvar)>,
    exit_thread: Arc<Mutex<Option<std::thread::JoinHandle<()>>>>,
}

impl RuntimeKiller for ExitTriggeringKiller {
    fn kill(&mut self) -> Result<()> {
        let on_exit = self.on_exit.take().expect("exit callback is present");
        let started = Arc::clone(&self.started);
        let handle = std::thread::spawn(move || {
            let (lock, cvar) = &*started;
            *lock.lock().unwrap() = true;
            cvar.notify_all();
            on_exit(pty_runner::PtyRunResult {
                status: "killed",
                exit_code: None,
            });
        });
        let (lock, cvar) = &*self.started;
        let mut guard = lock.lock().unwrap();
        while !*guard {
            guard = cvar.wait(guard).unwrap();
        }
        drop(guard);
        std::thread::yield_now();
        *self.exit_thread.lock().unwrap() = Some(handle);
        Ok(())
    }
}

struct RegistryLockCheckingKiller {
    sessions: Weak<Mutex<HashMap<String, LiveSessionHandle>>>,
    dropped_after_unlock: Arc<AtomicBool>,
}

impl RuntimeKiller for RegistryLockCheckingKiller {
    fn kill(&mut self) -> Result<()> {
        Ok(())
    }
}

impl Drop for RegistryLockCheckingKiller {
    fn drop(&mut self) {
        let dropped_after_unlock = match self.sessions.upgrade() {
            Some(sessions) => sessions.try_lock().is_ok(),
            None => true,
        };
        self.dropped_after_unlock
            .store(dropped_after_unlock, Ordering::Release);
    }
}

/// `Write` impl whose `write` blocks until a kill signal is set.
/// Used to simulate a stream-mode child that has stopped reading
/// stdin — we want `kill_session` to succeed even while
/// `send_input` is mid-write to that exact session.
#[derive(Clone)]
struct BlockingWriter {
    entered: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    unblock: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

impl Write for BlockingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let (entered_lock, entered_cvar) = &*self.entered;
        *entered_lock.lock().unwrap() = true;
        entered_cvar.notify_all();
        let (lock, cvar) = &*self.unblock;
        let mut guard = lock.lock().unwrap();
        while !*guard {
            guard = cvar.wait(guard).unwrap();
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct PolicyUntouchedRuntime;
impl SessionRuntime for PolicyUntouchedRuntime {
    fn launch_session(&self, _: &SessionLaunch) -> Result<()> {
        panic!("denied request launched");
    }
    fn send_input(&self, _: &str, _: &serde_json::Value) -> Result<()> {
        panic!("denied request accessed runtime");
    }
    fn kill_session(&self, _: &str) -> Result<()> {
        panic!("denied request accessed runtime");
    }
    fn event_writer_health(&self) -> Option<crate::event_writer::EventWriterHealth> {
        panic!("policy request inspected runtime health");
    }
}

/// A live-registry killer whose harness sits in a fixed process group.
struct GroupedKiller(u32);

impl RuntimeKiller for GroupedKiller {
    fn kill(&mut self) -> Result<()> {
        Ok(())
    }

    fn process_group(&self) -> Option<u32> {
        Some(self.0)
    }
}

fn register_for_liveness(
    runtime: &LiveSessionRuntime,
    id: &str,
    killer: Box<dyn RuntimeKiller>,
) -> Result<()> {
    runtime.register(id.to_string(), Box::new(SharedBuffer::default()), killer)
}

fn lost_ids(lost: &[LostSession]) -> Vec<&str> {
    lost.iter().map(|session| session.id.as_str()).collect()
}

fn statuses(coven_home: &Path) -> Result<Vec<crate::store::SessionRecord>> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    crate::store::list_sessions(&conn)
}

fn windows_status_fixture(process_creation_time: Option<&str>) -> String {
    let mut status = serde_json::json!({
        "pid": 12345,
        "startedAt": "2026-04-27T10:00:00Z",
        "socket": "coven-daemon-v1-fixture.sock",
    });
    if let Some(process_creation_time) = process_creation_time {
        status["processCreationTime"] = serde_json::Value::String(process_creation_time.to_owned());
    }
    status.to_string()
}

#[cfg(windows)]
fn inherited_legacy_windows_status(
    coven_home: &Path,
    pid: u32,
    socket: Option<String>,
) -> Result<DaemonStatus> {
    use std::hash::{DefaultHasher, Hash, Hasher};

    let socket = socket.unwrap_or_else(|| {
        let mut hasher = DefaultHasher::new();
        coven_home.to_string_lossy().hash(&mut hasher);
        format!("coven-daemon-{:016x}.sock", hasher.finish())
    });
    let status = DaemonStatus {
        pid,
        started_at: "2026-04-27T10:00:00Z".to_owned(),
        socket,
        process_creation_time: None,
    };
    write_inherited_windows_status(coven_home, serde_json::to_vec(&status)?)?;
    Ok(status)
}

#[cfg(unix)]
fn stop_against_substituted_numeric_pid(
    deadline: LifecycleDeadline,
) -> Result<(anyhow::Error, bool)> {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir()?;
    ensure_private_coven_home(temp_dir.path())?;
    // Killed on every path; it only has to outlive the stop's deadline.
    struct KillOnDrop(std::process::Child);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let child = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn substituted process")?;
    let mut substituted = KillOnDrop(child);
    let canonical_home = std::fs::canonicalize(temp_dir.path())?;
    let status = DaemonStatus {
        pid: substituted.0.id(),
        started_at: "2026-08-16T12:00:00Z".to_owned(),
        socket: daemon_socket_path(&canonical_home)
            .to_string_lossy()
            .into_owned(),
        process_creation_time: None,
    };
    let listener = UnixListener::bind(daemon_socket_path(temp_dir.path()))?;
    std::fs::set_permissions(
        daemon_socket_path(temp_dir.path()),
        std::fs::Permissions::from_mode(0o600),
    )?;
    let server_status = status.clone();
    let server = std::thread::spawn(move || -> Result<()> {
        let (mut stream, _) = listener.accept()?;
        let mut request = String::new();
        stream.read_to_string(&mut request)?;
        let (code, reason, body) =
            if request.starts_with("POST /api/v1/internal/lifecycle/shutdown HTTP/1.1\r\n") {
                (
                    202,
                    "Accepted",
                    serde_json::json!({
                        "ok": true,
                        "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                        "capabilities": { "structuredErrors": true },
                        "daemon": server_status,
                    })
                    .to_string(),
                )
            } else {
                (
                    200,
                    "OK",
                    serde_json::json!({
                        "ok": true,
                        "apiVersion": crate::api::COVEN_API_NAMED_VERSION,
                        "covenVersion": crate::api::coven_version(),
                        "capabilities": { "structuredErrors": true },
                        "daemon": server_status,
                    })
                    .to_string(),
                )
            };
        write!(
            stream,
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        Ok(())
    });

    let stopped =
        SystemDaemonStopController.stop_verified_daemon(&canonical_home, &status, deadline);
    // A client that gave up before connecting leaves the server in accept;
    // this connection releases it, and is refused if it already finished.
    match UnixStream::connect(daemon_socket_path(temp_dir.path())) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => {}
        // Joining now could block forever on a server still in accept.
        Err(error) => anyhow::bail!("could not release the fixture server: {error}"),
    }
    let served = server.join().expect("substitute server thread");
    let still_running = substituted.0.try_wait()?.is_none();
    let error = match stopped {
        Ok(_) => anyhow::bail!("the connected peer must not authenticate a substituted pid"),
        Err(error) => error,
    };
    // The release connection sends nothing, so the server's own result
    // says nothing about the stop when the client never reached it.
    if error.to_string().contains("connected peer pid") {
        served?;
    }
    Ok((error, still_running))
}

struct RecoveringLifecycleStopController {
    recovered: Option<DaemonStatus>,
    authenticated: bool,
    stopped: std::sync::Arc<std::sync::Mutex<Vec<DaemonStatus>>>,
}

impl DaemonStopController for RecoveringLifecycleStopController {
    fn stop_verified_daemon(
        &self,
        _coven_home: &Path,
        status: &DaemonStatus,
        _deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome> {
        self.stopped.lock().unwrap().push(status.clone());
        Ok(VerifiedStopOutcome::Exited)
    }

    fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
        Ok(RecordedProcessState::Gone)
    }

    fn status_matches_running_daemon(
        &self,
        _coven_home: &Path,
        status: &DaemonStatus,
        _deadline: LifecycleDeadline,
    ) -> Result<bool> {
        Ok(self.authenticated && self.recovered.as_ref() == Some(status))
    }

    fn status_from_default_socket(
        &self,
        _coven_home: &Path,
        _deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        Ok(self.recovered.clone())
    }
}

struct FakeStopController {
    pid_alive: bool,
    exited_after_signal: bool,
    signal_error: Option<String>,
    verified_daemon: bool,
    signaled: std::sync::Arc<std::sync::Mutex<usize>>,
}

impl DaemonStopController for FakeStopController {
    fn stop_verified_daemon(
        &self,
        _coven_home: &Path,
        _status: &DaemonStatus,
        _deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome> {
        if !self.verified_daemon {
            return Ok(VerifiedStopOutcome::Unverified);
        }
        *self.signaled.lock().unwrap() += 1;
        match &self.signal_error {
            Some(_) if !self.pid_alive => Ok(VerifiedStopOutcome::Exited),
            Some(error) => anyhow::bail!(error.clone()),
            None if self.exited_after_signal => Ok(VerifiedStopOutcome::Exited),
            None => Ok(VerifiedStopOutcome::TimedOut),
        }
    }

    fn recorded_process_state(&self, _status: &DaemonStatus) -> Result<RecordedProcessState> {
        Ok(if self.pid_alive {
            RecordedProcessState::Matching
        } else {
            RecordedProcessState::Gone
        })
    }

    fn status_matches_running_daemon(
        &self,
        _coven_home: &Path,
        _status: &DaemonStatus,
        _deadline: LifecycleDeadline,
    ) -> Result<bool> {
        Ok(self.verified_daemon)
    }
}

struct FakeStartController {
    started: std::sync::Arc<std::sync::Mutex<usize>>,
    running_after_start: bool,
}

impl DaemonStartController for FakeStartController {
    fn start_background_server(
        &self,
        coven_home: &Path,
        _current_exe: &Path,
        started_at: String,
    ) -> Result<DaemonStatus> {
        *self.started.lock().unwrap() += 1;
        let status = DaemonStatus {
            pid: 54321,
            started_at,
            socket: test_daemon_status_socket(coven_home),
            process_creation_time: None,
        };
        write_status(coven_home, &status)?;
        Ok(status)
    }

    fn wait_for_running_daemon(
        &self,
        _coven_home: &Path,
        status: &DaemonStatus,
        _deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        Ok(self.running_after_start.then(|| status.clone()))
    }
}

fn session_record(id: &str) -> crate::store::SessionRecord {
    crate::store::SessionRecord {
        id: id.to_string(),
        project_root: "/repo".to_string(),
        harness: "codex".to_string(),
        title: format!("Session {id}"),
        status: "running".to_string(),
        exit_code: None,
        archived_at: None,
        created_at: "2026-04-27T07:00:00Z".to_string(),
        updated_at: "2026-04-27T07:00:00Z".to_string(),
        conversation_id: None,
        familiar_id: None,
        execution_binding: None,
        labels: Vec::new(),
        visibility: "private".to_string(),
        external: false,
        transcript_path: None,
    }
}

fn session_status(sessions: &[crate::store::SessionRecord], id: &str) -> String {
    sessions
        .iter()
        .find(|session| session.id == id)
        .map(|session| session.status.clone())
        .unwrap_or_default()
}

fn serve_legacy_pipe_fixture_connection<R: Read, W: Write>(
    read: R,
    write: W,
    home: &Path,
    status: &DaemonStatus,
    ordinal: usize,
) -> Result<bool> {
    let mut reader = BufReader::new(read);
    if reader
        .fill_buf()
        .with_context(|| format!("inspect legacy fixture connection {ordinal}"))?
        .is_empty()
    {
        return Ok(false);
    }
    handle_http_stream(
        reader,
        write,
        home,
        Some(status.clone()),
        &LiveSessionRuntime::default(),
        None,
        HostGuard::Disabled,
    )
    .with_context(|| format!("legacy fixture health connection {ordinal}"))?;
    Ok(true)
}

#[cfg(windows)]
fn run_legacy_pipe_fixture(observe_empty_connection: bool) -> Result<()> {
    use coven_client::{DaemonClient, DaemonEndpoint};
    use interprocess::{
        local_socket::{prelude::*, GenericNamespaced, ListenerNonblockingMode, ListenerOptions},
        os::windows::local_socket::ListenerOptionsExt,
    };
    use std::{
        hash::{DefaultHasher, Hash, Hasher},
        os::windows::fs::OpenOptionsExt,
        sync::mpsc,
        thread,
    };

    // A harness hang guard, not a discovery/request deadline or timing assertion.
    const FIXTURE_GUARD: Duration = Duration::from_secs(30);
    let temp_dir = tempfile::tempdir()?;
    let mut hasher = DefaultHasher::new();
    temp_dir.path().to_string_lossy().hash(&mut hasher);
    let pipe_name = format!("coven-daemon-{:016x}.sock", hasher.finish());
    let name = pipe_name
        .clone()
        .to_ns_name::<GenericNamespaced>()
        .expect("legacy pipe name");
    let listener = ListenerOptions::new()
        .name(name)
        .security_descriptor(owner_only_pipe_security_descriptor()?)
        .create_sync()
        .expect("bind protected legacy pipe");
    listener.set_nonblocking(ListenerNonblockingMode::Accept)?;
    let status = DaemonStatus {
        pid: 12345,
        started_at: "2026-04-27T10:00:00Z".to_string(),
        socket: pipe_name,
        process_creation_time: None,
    };
    write_inherited_windows_status(temp_dir.path(), serde_json::to_vec(&status)?)?;

    let started = std::time::Instant::now();
    let trace = move |phase: &str, connection: usize| {
        eprintln!(
            "legacy_pipe_fixture phase={phase} connection={connection} elapsed_us={}",
            started.elapsed().as_micros()
        );
    };
    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (discovered_tx, discovered_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    thread::scope(|scope| -> Result<()> {
        // Only the bounded client runs in a worker. Closing the listener and
        // continuation channel below also unblocks it on server errors.
        let home = temp_dir.path();
        let client_status = &status;
        let client = scope.spawn(move || -> Result<_> {
            if observe_empty_connection {
                let metadata = std::fs::OpenOptions::new()
                    .access_mode(windows_sys::Win32::Storage::FileSystem::READ_CONTROL)
                    .open(format!(r"\\.\pipe\{}", client_status.socket))
                    .context("open fixture metadata handle")?;
                accepted_rx
                    .recv_timeout(FIXTURE_GUARD)
                    .context("wait for fixture metadata acceptance")?;
                drop(metadata);
            }

            trace("client-discovery-begin", 0);
            let endpoint = DaemonEndpoint::discover(home)
                .map_err(anyhow::Error::new)
                .context("legacy fixture client discovery")?;
            anyhow::ensure!(
                endpoint.is_owner_local(),
                "discovery must remain owner-local"
            );
            trace("client-discovery-ready", 0);
            discovered_tx
                .send(())
                .context("signal completed discovery")?;
            continue_rx
                .recv_timeout(FIXTURE_GUARD)
                .context("wait for fixture caller-health release")?;
            trace("client-health-begin", 0);
            let health = DaemonClient::new(endpoint)
                .health()
                .map_err(anyhow::Error::new)
                .context("legacy fixture caller health")?;
            trace("client-health-ready", 0);
            Ok(health)
        });

        let server_result = (|| -> Result<()> {
            let mut served = 0;
            let mut empty = 0;
            let mut accepted = 0;
            while served < 2 {
                trace("accept-begin", accepted + 1);
                let conn = loop {
                    anyhow::ensure!(
                        started.elapsed() < FIXTURE_GUARD,
                        "legacy fixture accept hang guard expired after {:?}",
                        started.elapsed()
                    );
                    match listener.accept() {
                        Ok(conn) => break conn,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            anyhow::ensure!(
                                !client.is_finished(),
                                "legacy fixture client exited after {served} health requests"
                            );
                            thread::yield_now();
                        }
                        Err(error) => {
                            return Err(error).context("accept legacy fixture connection")
                        }
                    }
                };
                accepted += 1;
                trace("accept-ready", accepted);
                accepted_tx.send(()).context("signal fixture acceptance")?;
                if serve_legacy_pipe_fixture_connection(
                    &conn,
                    &conn,
                    temp_dir.path(),
                    &status,
                    accepted,
                )? {
                    served += 1;
                    trace("health-handler-ready", accepted);
                    if served == 1 {
                        // Hold the first health stream until real discovery
                        // has closed its ACL-only handle, before accepting again.
                        discovered_rx
                            .recv_timeout(FIXTURE_GUARD)
                            .context("wait for discovery before the next accept")?;
                        trace("discovery-complete-before-next-accept", accepted);
                        continue_tx.send(()).context("release caller health")?;
                    }
                } else {
                    empty += 1;
                    trace("observed-empty-connection", accepted);
                }
                drop(conn);
                trace("connection-dropped", accepted);
            }
            assert_eq!(served, 2);
            assert_eq!(empty, usize::from(observe_empty_connection));
            assert_eq!(accepted, served + empty);
            Ok(())
        })();
        drop(listener);
        drop(continue_tx);
        drop(accepted_tx);
        let client_result = client
            .join()
            .map_err(|_| anyhow::anyhow!("legacy fixture client thread panicked"))
            .and_then(std::convert::identity);
        let health = match (server_result, client_result) {
            (Ok(()), result) => result?,
            (Err(server), Ok(_)) => return Err(server),
            (Err(server), Err(client)) => {
                return Err(server)
                    .context(format!("legacy fixture client also failed: {client:#}"));
            }
        };
        assert_eq!(health.api_version, "coven.daemon.v1");
        Ok(())
    })
}

fn run_startup_diagnostic_subprocess(test_name: &str) -> Result<bool> {
    const CHILD_ENV: &str = "COVEN_TEST_STARTUP_DIAGNOSTIC_CHILD";
    if std::env::var_os(CHILD_ENV).as_deref() == Some(std::ffi::OsStr::new(test_name)) {
        return Ok(false);
    }
    // A stalled log must not hold the process-global mutex for other tests.
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test_name, "--nocapture"])
        .env(CHILD_ENV, test_name)
        .output()?;
    assert!(
        output.status.success(),
        "isolated startup diagnostic test failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(true)
}

#[cfg(unix)]
#[test]
fn startup_budget_observation_does_not_wait_for_a_fifo_reader() -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    if run_startup_diagnostic_subprocess(
        "daemon::tests::startup_budget_observation_does_not_wait_for_a_fifo_reader",
    )? {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let fifo = daemon_recovery_log_path(home.path());
    let c_fifo = std::ffi::CString::new(fifo.as_os_str().as_bytes())?;
    assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
    let worker_home = home.path().to_path_buf();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    let worker = std::thread::spawn(move || {
        let result = start_with_budget_observation(
            &FakeStartController {
                started: std::sync::Arc::default(),
                running_after_start: true,
            },
            &worker_home,
            Path::new("coven"),
            "synthetic-start".to_owned(),
            LifecycleDeadline::from_instant(started + DAEMON_LIFECYCLE_TIMEOUT),
        );
        let _ = finished_tx.send(result);
    });
    // A hang guard, not extra lifecycle budget. Release a regressed blocking
    // open before asserting so no worker or global log lock is stranded.
    let completion = finished_rx.recv_timeout(Duration::from_secs(10));
    let returned_without_reader = completion.is_ok();
    let reader = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&fifo)?;
    let result = match completion {
        Ok(result) => result,
        Err(_) => finished_rx.recv_timeout(Duration::from_secs(10))?,
    };
    worker.join().expect("startup worker panicked");
    drop(reader);
    assert!(
        returned_without_reader,
        "startup diagnostics waited for a FIFO reader; elapsed={:?}",
        started.elapsed()
    );
    assert_eq!(result?.pid, 54321);
    Ok(())
}

#[test]
fn startup_budget_observation_bounds_log_lock_contention() -> Result<()> {
    if run_startup_diagnostic_subprocess(
        "daemon::tests::startup_budget_observation_bounds_log_lock_contention",
    )? {
        return Ok(());
    }
    let home = tempfile::tempdir()?;
    let guard = recovery_log_lock().lock().unwrap();
    let worker_home = home.path().to_path_buf();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let started = Instant::now();
    let worker = std::thread::spawn(move || {
        let result = start_with_budget_observation(
            &FakeStartController {
                started: std::sync::Arc::default(),
                running_after_start: true,
            },
            &worker_home,
            Path::new("coven"),
            "synthetic-start".to_owned(),
            LifecycleDeadline::from_instant(started + Duration::from_millis(200)),
        );
        let _ = finished_tx.send(result);
    });
    // The lock cannot become available before this observation; the large
    // timeout only bounds a regression and leaves room for runner load.
    let completion = finished_rx.recv_timeout(Duration::from_secs(10));
    let returned_with_lock_held = completion.is_ok();
    drop(guard);
    let result = match completion {
        Ok(result) => result,
        Err(_) => finished_rx.recv_timeout(Duration::from_secs(10))?,
    };
    worker.join().expect("startup worker panicked");
    assert!(
        returned_with_lock_held,
        "startup diagnostics waited for the log lock; elapsed={:?}",
        started.elapsed()
    );
    assert!(result
        .expect_err("the original diagnostic budget must expire")
        .to_string()
        .contains("timed out recording startup budget observations"));
    Ok(())
}
