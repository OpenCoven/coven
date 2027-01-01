use super::*;

pub fn daemon_status_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon.json")
}

pub fn daemon_socket_path(coven_home: &Path) -> PathBuf {
    coven_home.join("coven.sock")
}

/// Half-closes a request on the daemon socket once all of its bytes are
/// written.
///
/// The daemon answers as soon as it has read the request line, the headers and
/// the declared body, then closes the connection without waiting for this
/// half-close. When that close lands first, macOS fails `shutdown` with
/// `ENOTCONN` (Linux reports success), although the whole response is still
/// queued for reading. `NotConnected` here therefore means the daemon already
/// finished: return `Ok` and let reading the response decide the outcome. A
/// daemon that closed without answering still fails there, with an empty
/// response. Every other error is returned unchanged (coven#1641).
#[cfg(unix)]
pub(crate) fn finish_daemon_request(
    stream: &std::os::unix::net::UnixStream,
) -> std::io::Result<()> {
    match stream.shutdown(std::net::Shutdown::Write) {
        Err(error) if error.kind() == std::io::ErrorKind::NotConnected => Ok(()),
        result => result,
    }
}

/// `(length, limit)` in bytes when the daemon socket for `coven_home` is too
/// long to bind: `sun_path` must hold the path and its NUL terminator (103
/// usable bytes on macOS, 107 on Linux). Always `None` where the daemon
/// listens on a named pipe. Pass the canonical home, since that is the path
/// the daemon binds (coven#1345).
pub(crate) fn socket_path_overflow(coven_home: &Path) -> Option<(usize, usize)> {
    #[cfg(unix)]
    {
        let length = daemon_socket_path(coven_home).as_os_str().as_bytes().len();
        let limit = std::mem::size_of::<libc::sockaddr_un>()
            - std::mem::offset_of!(libc::sockaddr_un, sun_path)
            - 1;
        (length > limit).then_some((length, limit))
    }
    #[cfg(not(unix))]
    {
        let _ = coven_home;
        None
    }
}

/// Refuses a home whose socket cannot be bound, naming the path and the
/// limit, before a daemon is spawned to fail where nobody sees its error.
pub(super) fn ensure_socket_path_fits(coven_home: &Path) -> Result<()> {
    if let Some((length, limit)) = socket_path_overflow(coven_home) {
        anyhow::bail!(
            "Coven daemon socket path {} is {length} bytes, but Unix sockets on this platform \
             allow at most {limit}; set COVEN_HOME to a shorter directory (symlinks are \
             resolved first)",
            daemon_socket_path(coven_home).display()
        );
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DaemonIpcPlatform {
    // Each variant is constructed only under its own cfg and in tests; the
    // enum keeps the pipe-vs-socket rule exercised on every platform.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix,
    #[cfg_attr(not(windows), allow(dead_code))]
    Windows,
}

pub(super) fn daemon_windows_pipe_name(coven_home: &Path) -> Result<String> {
    #[cfg(windows)]
    {
        coven_client::owner_only_windows_pipe_name(coven_home).map_err(anyhow::Error::new)
    }
    #[cfg(not(windows))]
    {
        let _ = coven_home;
        anyhow::bail!("Windows daemon pipe identity is unavailable on this platform")
    }
}

pub(super) fn daemon_startup_status_socket_for_platform(
    coven_home: &Path,
    platform: DaemonIpcPlatform,
) -> Result<String> {
    Ok(match platform {
        DaemonIpcPlatform::Unix => daemon_socket_path(coven_home)
            .to_str()
            .context(
                "canonical Coven daemon socket is not valid UTF-8; daemon status JSON requires \
                 UTF-8 paths",
            )?
            .to_owned(),
        DaemonIpcPlatform::Windows => daemon_windows_pipe_name(coven_home)?,
    })
}

pub(super) fn daemon_startup_status_socket(coven_home: &Path) -> Result<String> {
    #[cfg(windows)]
    {
        daemon_startup_status_socket_for_platform(coven_home, DaemonIpcPlatform::Windows)
    }
    #[cfg(not(windows))]
    {
        daemon_startup_status_socket_for_platform(coven_home, DaemonIpcPlatform::Unix)
    }
}

// Fail closed when daemon state already exists but is owned by a different
// user: a path we do not own could have been planted by another local user to
// capture the socket, status, or SQLite ledger. See docs/AUTH.md
// "Current hardening gap" — COVEN_HOME and the socket must be owned by the
// current user. Kept pure (uid passed in) so the refusal is unit-testable
// without a root-owned fixture.
#[cfg(unix)]
pub(super) fn check_owned_by_current_user(path: &Path, owner_uid: u32, euid: u32) -> Result<()> {
    if owner_uid != euid {
        anyhow::bail!(
            "refusing to use {}: it is owned by uid {owner_uid}, not the current user (uid {euid})",
            path.display()
        );
    }
    Ok(())
}

pub(super) const COVEN_HOME_RECOVERY: &str = "Check COVEN_HOME and access to its parent directory. Keep existing files in place. \
    For a separate profile, set COVEN_HOME to a new private directory you own and retry `coven doctor`.";

#[cfg(unix)]
pub(crate) fn ensure_private_coven_home(coven_home: &Path) -> Result<()> {
    // Fail closed if the home already exists as a symlink: following it would
    // let anyone able to plant the link redirect daemon state (socket, status,
    // SQLite ledger) outside the trusted directory. See docs/AUTH.md
    // "Current hardening gap".
    if let Ok(metadata) = std::fs::symlink_metadata(coven_home) {
        if metadata.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to use Coven home {}: path is a symlink. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            );
        }
        // SAFETY: geteuid() only reads the calling process's effective uid and
        // cannot fail.
        check_owned_by_current_user(coven_home, metadata.uid(), unsafe { libc::geteuid() })?;
    }
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home).with_context(|| {
            format!(
                "failed to create Coven home {}. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            )
        })?;
    }
    std::fs::set_permissions(coven_home, std::fs::Permissions::from_mode(0o700)).with_context(
        || {
            format!(
                "failed to set Coven home permissions {}",
                coven_home.display()
            )
        },
    )?;
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn ensure_private_coven_home(coven_home: &Path) -> Result<()> {
    #[cfg(windows)]
    if let Ok(metadata) = std::fs::symlink_metadata(coven_home) {
        if metadata.file_type().is_symlink() {
            anyhow::bail!(
                "refusing to use Coven home {}: path is a symlink. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            );
        }
    }
    if !coven_home.is_dir() {
        crate::durable_fs::create_dir_all(coven_home).with_context(|| {
            format!(
                "failed to create Coven home {}. {COVEN_HOME_RECOVERY}",
                coven_home.display()
            )
        })?;
    }
    #[cfg(windows)]
    set_windows_owner_only_directory_security(coven_home)?;
    Ok(())
}

#[cfg(any(windows, test))]
pub(super) const WINDOWS_OWNER_ONLY_DIRECTORY_DACL_SDDL: &str = "D:P(A;OICI;GA;;;OW)";

#[cfg(windows)]
pub(super) fn set_windows_owner_only_directory_security(path: &Path) -> Result<()> {
    use std::{ffi::OsStr, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Security::{
        Authorization::{
            ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        },
        GetSecurityDescriptorDacl, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let descriptor_sddl: Vec<u16> = OsStr::new(WINDOWS_OWNER_ONLY_DIRECTORY_DACL_SDDL)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut descriptor = ptr::null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            descriptor_sddl.as_ptr(),
            1,
            &mut descriptor,
            ptr::null_mut(),
        ) == 0
    } {
        return Err(std::io::Error::last_os_error())
            .context("failed to build owner-only Windows security descriptor");
    }
    let _descriptor = WindowsLocalAllocation(descriptor);
    let mut dacl_present = 0;
    let mut dacl = ptr::null_mut();
    let mut dacl_defaulted = 0;
    if unsafe {
        GetSecurityDescriptorDacl(
            descriptor,
            &mut dacl_present,
            &mut dacl,
            &mut dacl_defaulted,
        ) == 0
    } || dacl_present == 0
        || dacl.is_null()
    {
        anyhow::bail!("owner-only Windows security descriptor did not contain a DACL");
    }

    let owner = current_windows_user_sid()?;
    let path: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let status = unsafe {
        SetNamedSecurityInfoW(
            path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION
                | DACL_SECURITY_INFORMATION
                | PROTECTED_DACL_SECURITY_INFORMATION,
            owner.as_ptr(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if status != 0 {
        anyhow::bail!("failed to set owner-only security on Coven path: Windows error {status}");
    }
    Ok(())
}

#[cfg(any(windows, test))]
pub(super) struct WindowsTokenBuffer {
    pub(super) words: Vec<usize>,
}

#[cfg(any(windows, test))]
impl WindowsTokenBuffer {
    pub(super) fn new(byte_len: usize) -> Self {
        let word_len = byte_len.max(1).div_ceil(std::mem::size_of::<usize>());
        Self {
            words: vec![0; word_len],
        }
    }

    pub(super) fn as_mut_ptr(&mut self) -> *mut std::ffi::c_void {
        self.words.as_mut_ptr().cast()
    }

    #[cfg(windows)]
    pub(super) fn as_ptr(&self) -> *const std::ffi::c_void {
        self.words.as_ptr().cast()
    }

    pub(super) fn byte_capacity(&self) -> usize {
        self.words.len() * std::mem::size_of::<usize>()
    }
}

#[cfg(windows)]
const _: () = assert!(
    std::mem::align_of::<usize>()
        >= std::mem::align_of::<windows_sys::Win32::Security::TOKEN_USER>()
);

#[cfg(windows)]
pub(super) struct WindowsSid(WindowsTokenBuffer);

#[cfg(windows)]
impl WindowsSid {
    pub(super) fn as_ptr(&self) -> windows_sys::Win32::Security::PSID {
        self.0.as_ptr().cast_mut()
    }

    pub(super) fn to_sddl_string(&self) -> Result<String> {
        use std::ptr;
        use widestring::U16CStr;
        use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;

        let mut string_sid = ptr::null_mut();
        if unsafe { ConvertSidToStringSidW(self.as_ptr(), &mut string_sid) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to serialize current Windows user SID");
        }
        let _string_sid = WindowsLocalAllocation(string_sid.cast());
        unsafe { U16CStr::from_ptr_str(string_sid) }
            .to_string()
            .context("current Windows user SID was not valid UTF-16")
    }
}

#[cfg(windows)]
pub(super) fn current_windows_user_sid() -> Result<WindowsSid> {
    use std::{mem::size_of, ptr};
    use windows_sys::Win32::{
        Foundation::{GetLastError, ERROR_INSUFFICIENT_BUFFER},
        Security::{
            CopySid, GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    let mut process_token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut process_token) == 0 } {
        return Err(std::io::Error::last_os_error())
            .context("failed to inspect current Windows user");
    }
    let _token = WindowsHandle(process_token);
    let mut bytes = 0;
    let initial =
        unsafe { GetTokenInformation(process_token, TokenUser, ptr::null_mut(), 0, &mut bytes) };
    if initial != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || bytes == 0 {
        anyhow::bail!("failed to size current Windows user token");
    }
    let mut buffer = WindowsTokenBuffer::new(bytes as usize);
    if unsafe {
        GetTokenInformation(
            process_token,
            TokenUser,
            buffer.as_mut_ptr(),
            bytes,
            &mut bytes,
        ) == 0
    } {
        return Err(std::io::Error::last_os_error())
            .context("failed to read current Windows user token");
    }
    if (bytes as usize) < size_of::<TOKEN_USER>() || bytes as usize > buffer.byte_capacity() {
        anyhow::bail!("current Windows user token returned an invalid size");
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    if user.User.Sid.is_null() {
        anyhow::bail!("current Windows user token had no SID");
    }
    let length = unsafe { GetLengthSid(user.User.Sid) } as usize;
    if length == 0 {
        anyhow::bail!("current Windows user token had an invalid SID");
    }
    let mut sid = WindowsTokenBuffer::new(length);
    if unsafe { CopySid(length as u32, sid.as_mut_ptr(), user.User.Sid) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to copy current Windows user SID");
    }
    Ok(WindowsSid(sid))
}

#[cfg(windows)]
pub(super) struct WindowsHandle(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for WindowsHandle {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

#[cfg(windows)]
pub(super) struct WindowsLocalAllocation(pub(super) *mut std::ffi::c_void);

#[cfg(windows)]
impl Drop for WindowsLocalAllocation {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::LocalFree(self.0);
        }
    }
}

pub fn background_server_spec(
    current_exe: &Path,
    coven_home: &Path,
    started_at: &str,
) -> DaemonSpawnSpec {
    DaemonSpawnSpec {
        program: current_exe.to_path_buf(),
        args: vec![
            "daemon".to_string(),
            "serve".to_string(),
            "--managed-started-at".to_string(),
            started_at.to_owned(),
        ],
        coven_home: coven_home.to_path_buf(),
    }
}

#[cfg(not(windows))]
pub fn start_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<DaemonStatus> {
    prevent_background_server_stdio_handle_leaks()?;
    start_background_server_with_spawn(coven_home, current_exe, started_at, |spec| {
        background_server_command(spec)
            .spawn()
            .map(|child| child.id())
            .with_context(|| format!("failed to start Coven daemon {}", spec.program.display()))
    })
}

pub(super) fn start_background_server_with_spawn(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    spawn: impl FnOnce(&DaemonSpawnSpec) -> Result<u32>,
) -> Result<DaemonStatus> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    ensure_socket_path_fits(&coven_home)?;
    let spec = background_server_spec(current_exe, &coven_home, &started_at);
    let pid = spawn(&spec)?;
    Ok(DaemonStatus {
        pid,
        started_at,
        socket: daemon_startup_status_socket(&coven_home)?,
        process_creation_time: None,
    })
}

#[cfg(windows)]
pub(super) fn prevent_background_server_stdio_handle_leaks() -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };

    // `CreateProcessW(..., bInheritHandles=TRUE, ...)` inherits every handle
    // still marked inheritable in the launcher, not only the null std handles
    // Rust creates for the detached `daemon serve` child. When `daemon start`
    // itself was launched with captured stdout/stderr, those inherited capture
    // handles otherwise stay open for the daemon's lifetime and the caller
    // never observes pipe EOF/Child `close` after the launcher exits.
    //
    // Clearing HANDLE_FLAG_INHERIT does not close these handles or prevent the
    // launcher from writing its normal diagnostics. Rust creates inheritable
    // duplicates for any later child whose stdio is intentionally inherited;
    // the daemon child below receives its own null std handles.
    for (label, stream) in [
        ("stdin", STD_INPUT_HANDLE),
        ("stdout", STD_OUTPUT_HANDLE),
        ("stderr", STD_ERROR_HANDLE),
    ] {
        let handle = unsafe { GetStdHandle(stream) };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(std::io::Error::last_os_error()).with_context(|| {
                format!("failed to prevent inherited {label} from leaking into Coven daemon")
            });
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub(super) fn prevent_background_server_stdio_handle_leaks() -> Result<()> {
    Ok(())
}

pub(super) fn background_server_command(spec: &DaemonSpawnSpec) -> Command {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .env("COVEN_HOME", &spec.coven_home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_background_server_command(&mut command);
    command
}

#[cfg(windows)]
pub(super) fn configure_background_server_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;

    command.creation_flags(windows_daemon_creation_flags());
}

#[cfg(not(windows))]
pub(super) fn configure_background_server_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // `Command` gives the daemon null standard streams, but on Unix every
    // other descriptor the caller of `daemon start` left inheritable would
    // follow it into `daemon serve` and stay open for the daemon's lifetime.
    // A caller's pipe or FIFO then never reaches end of file for its reader
    // (#1806). This is the Unix counterpart of the Windows handle-inherit
    // clearing above. The daemon keeps only the descriptors it opens itself.
    //
    // SAFETY: the hook runs in the forked child before exec and only calls
    // async-signal-safe functions; it allocates nothing and takes no locks.
    unsafe {
        command.pre_exec(|| mark_inherited_descriptors_close_on_exec(3));
    }
}

/// Marks every descriptor at or above `from` close-on-exec, so it closes at
/// `execve` instead of reaching the new program. Marking rather than closing
/// leaves std's own close-on-exec exec-status pipe untouched. An error on a
/// descriptor that is open is returned, so `pre_exec` fails the spawn rather
/// than exec with that descriptor still inheritable. Only async-signal-safe
/// calls and no allocation, for use from `pre_exec`.
#[cfg(not(windows))]
pub(super) fn mark_inherited_descriptors_close_on_exec(from: libc::c_int) -> std::io::Result<()> {
    // SAFETY: getdtablesize only reads this process's descriptor limit.
    let limit = unsafe { libc::getdtablesize() };
    for fd in from..limit {
        mark_close_on_exec(fd)?;
    }
    Ok(())
}

/// Marks one descriptor close-on-exec, retrying an interrupted call. A
/// descriptor that is not open (`EBADF`) has nothing to inherit and is left
/// alone; any other failure is returned.
#[cfg(not(windows))]
pub(super) fn mark_close_on_exec(fd: libc::c_int) -> std::io::Result<()> {
    let flags = loop {
        // SAFETY: F_GETFD only reads this process's descriptor table.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 {
            break flags;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EBADF) => return Ok(()),
            _ => return Err(error),
        }
    };
    if flags & libc::FD_CLOEXEC != 0 {
        return Ok(());
    }
    loop {
        // SAFETY: F_SETFD only changes this descriptor's flags.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EINTR) {
            return Err(error);
        }
    }
}

#[cfg(all(test, not(windows)))]
mod close_on_exec_tests {
    use super::mark_close_on_exec;

    fn descriptor_flags(fd: libc::c_int) -> libc::c_int {
        // SAFETY: F_GETFD only reads this process's descriptor table.
        unsafe { libc::fcntl(fd, libc::F_GETFD) }
    }

    #[test]
    fn marks_an_inheritable_descriptor_close_on_exec() {
        let mut fds = [0; 2];
        // SAFETY: `fds` has room for the two descriptors pipe writes.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        for fd in fds {
            assert_eq!(descriptor_flags(fd) & libc::FD_CLOEXEC, 0, "fd {fd}");
            mark_close_on_exec(fd).unwrap();
            assert_ne!(descriptor_flags(fd) & libc::FD_CLOEXEC, 0, "fd {fd}");
            // Already marked: unchanged and still Ok.
            mark_close_on_exec(fd).unwrap();
            // SAFETY: this test owns the descriptor and closes it once.
            unsafe { libc::close(fd) };
        }
    }

    #[test]
    fn skips_a_descriptor_that_is_not_open() {
        // Far past any descriptor this process can hold, so F_GETFD fails
        // with EBADF. A just-closed number is not used: a concurrent test
        // could reuse it, and this call would then mark that test's
        // descriptor.
        mark_close_on_exec(1 << 20).unwrap();
    }
}

#[cfg(windows)]
pub(super) fn windows_daemon_creation_flags() -> u32 {
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

    DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
}

pub fn ensure_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<DaemonStatus> {
    let deadline = LifecycleOperation::Start.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    let status = ensure_background_server_with_controllers_until(
        &coven_home,
        current_exe,
        started_at,
        &SystemDaemonStopController,
        &SystemDaemonStartController::default(),
        deadline,
    )?;
    #[cfg(unix)]
    run_optional_lifecycle_diagnostic(deadline, move |deadline| {
        report_unreachable_duplicate_daemons(coven_home, status.pid, deadline);
    });
    Ok(status)
}

pub(crate) fn daemon_lifecycle_lock_path(coven_home: &Path) -> PathBuf {
    coven_home.join("daemon.lock")
}

#[cfg(unix)]
pub(super) fn report_unreachable_duplicate_daemons(
    coven_home: PathBuf,
    active_pid: u32,
    deadline: Instant,
) {
    use sysinfo::{ProcessesToUpdate, RefreshKind, System};

    let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || {
        optional_diagnostic_test_delay();
        if Instant::now() >= deadline {
            let _ = finished_tx.send(());
            return;
        }
        let Ok(mut sys) = System::new_with_specifics(RefreshKind::nothing()) else {
            return;
        };
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            duplicate_daemon_scan_refresh_kind(),
        );
        for (pid, process) in sys.processes() {
            if Instant::now() >= deadline {
                return;
            }
            if process_is_unreachable_duplicate_daemon_candidate(
                pid.as_u32(),
                active_pid,
                process.thread_kind(),
                process.cmd(),
                process.environ(),
                &coven_home,
            ) {
                append_daemon_recovery_log(
                    &coven_home,
                    &format!(
                        "preserved unreachable duplicate daemon pid={} active_pid={}: no authenticated lifecycle connection",
                        pid.as_u32(),
                        active_pid
                    ),
                );
            }
        }
        let _ = finished_tx.send(());
    });
    let remaining = deadline.saturating_duration_since(Instant::now());
    if !remaining.is_zero() {
        let _ = finished_rx.recv_timeout(remaining);
    }
}

/// Exactly what [`process_is_unreachable_duplicate_daemon_candidate`] reads:
/// each process's command line and environment. A full `refresh_all()` also
/// gathers CPU, memory, disk and user data for every process and took ~1 s
/// on a ~1,300-process macOS host, against ~20 ms for this (coven#1847).
#[cfg(unix)]
pub(super) fn duplicate_daemon_scan_refresh_kind() -> sysinfo::ProcessRefreshKind {
    use sysinfo::{ProcessRefreshKind, UpdateKind};

    ProcessRefreshKind::nothing()
        .with_cmd(UpdateKind::Always)
        .with_environ(UpdateKind::Always)
}

/// Upper bound on the time an optional diagnostic may run while a lifecycle
/// command holds the daemon lifecycle lock.
///
/// The lock is held until the command returns, so any time spent here is
/// charged to every concurrent lifecycle command waiting for the lock. Bounded
/// only by the caller's own deadline, a slow scan could hold the lock right up
/// to that deadline and leave a concurrent `daemon start` with no budget even
/// though the daemon it asked for is running (coven#1847).
#[cfg(unix)]
pub(super) const OPTIONAL_DIAGNOSTIC_BUDGET: Duration = Duration::from_millis(250);

#[cfg(unix)]
pub(super) fn optional_diagnostic_deadline(deadline: LifecycleDeadline, now: Instant) -> Instant {
    deadline.instant.min(now + OPTIONAL_DIAGNOSTIC_BUDGET)
}

#[cfg(unix)]
pub(super) fn run_optional_lifecycle_diagnostic(
    deadline: LifecycleDeadline,
    diagnostic: impl FnOnce(Instant),
) {
    if deadline
        .remaining("running optional daemon diagnostics")
        .is_ok()
    {
        diagnostic(optional_diagnostic_deadline(deadline, Instant::now()));
    }
}

#[cfg(all(unix, test))]
pub(super) static OPTIONAL_DIAGNOSTIC_DELAY_MILLIS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
pub(super) fn optional_diagnostic_test_delay() {
    #[cfg(test)]
    {
        // Poll rather than sleep once, so a test's reset ends the injected
        // delay instead of leaving a detached worker asleep past its test.
        let delay = OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.load(std::sync::atomic::Ordering::SeqCst);
        let until = Instant::now() + Duration::from_millis(delay);
        while Instant::now() < until
            && OPTIONAL_DIAGNOSTIC_DELAY_MILLIS.load(std::sync::atomic::Ordering::SeqCst) != 0
        {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(unix)]
pub(super) fn process_is_unreachable_duplicate_daemon_candidate(
    pid: u32,
    active_pid: u32,
    thread_kind: Option<sysinfo::ThreadKind>,
    cmd: &[std::ffi::OsString],
    environ: &[std::ffi::OsString],
    coven_home: &Path,
) -> bool {
    pid != active_pid
        && thread_kind.is_none()
        && process_is_coven_daemon_serve(cmd)
        && process_coven_home_matches(environ, coven_home)
}

#[cfg(unix)]
pub(super) fn process_is_coven_daemon_serve(cmd: &[std::ffi::OsString]) -> bool {
    cmd.windows(2)
        .any(|pair| pair[0].as_os_str() == "daemon" && pair[1].as_os_str() == "serve")
}

#[cfg(unix)]
pub(super) fn process_coven_home_matches(
    environ: &[std::ffi::OsString],
    coven_home: &Path,
) -> bool {
    environ.iter().any(|entry| {
        let bytes = entry.as_os_str().as_bytes();
        bytes
            .strip_prefix(b"COVEN_HOME=")
            .is_some_and(|value| value == coven_home.as_os_str().as_bytes())
    })
}

pub(super) struct DaemonLifecycleLock {
    pub(super) file: std::fs::File,
}

impl Drop for DaemonLifecycleLock {
    fn drop(&mut self) {
        let _ = FileExt::unlock(&self.file);
    }
}

pub(super) fn acquire_daemon_lifecycle_lock(coven_home: &Path) -> Result<DaemonLifecycleLock> {
    ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file(&lock_path).with_context(|| {
        format!(
            "failed to open daemon lifecycle lock {}",
            lock_path.display()
        )
    })?;
    file.lock_exclusive()
        .with_context(|| format!("failed to lock daemon lifecycle {}", lock_path.display()))?;
    Ok(DaemonLifecycleLock { file })
}

pub(super) fn acquire_daemon_lifecycle_lock_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<DaemonLifecycleLock> {
    ensure_windows_supervised_or_private_coven_home(coven_home)?;
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file(&lock_path).with_context(|| {
        format!(
            "failed to open daemon lifecycle lock {}",
            lock_path.display()
        )
    })?;
    loop {
        match file.try_lock_exclusive() {
            Ok(()) => return Ok(DaemonLifecycleLock { file }),
            Err(error) if crate::state_lock::is_lock_contended(&error) => {
                let remaining = deadline.remaining("waiting for Coven daemon lifecycle lock")?;
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to lock daemon lifecycle {}", lock_path.display())
                })
            }
        }
    }
}

pub(super) fn try_acquire_daemon_lifecycle_lock_in(
    coven_home: &Path,
    home_dir: &cap_std::fs::Dir,
) -> Result<Option<DaemonLifecycleLock>> {
    let lock_path = daemon_lifecycle_lock_path(coven_home);
    let file = crate::state_lock::open_lock_file_in(home_dir, "daemon.lock", &lock_path)
        .with_context(|| {
            format!(
                "failed to open daemon lifecycle lock {}",
                lock_path.display()
            )
        })?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(DaemonLifecycleLock { file })),
        Err(error) if crate::state_lock::is_lock_contended(&error) => Ok(None),
        Err(error) => Err(error)
            .with_context(|| format!("failed to lock daemon lifecycle {}", lock_path.display())),
    }
}

pub fn recover_orphaned_sessions(coven_home: &Path, updated_at: &str) -> Result<usize> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    crate::store::mark_running_sessions_orphaned(&conn, updated_at)
}

/// Remove the scoped read channel directories a previous daemon left behind.
/// Each holds an MCP configuration with a token, and no channel survives its
/// daemon, so none of them can be in use. Never fatal to startup.
#[cfg(unix)]
pub(crate) fn recover_stale_scoped_read_channels(coven_home: &Path) {
    use crate::automations::scoped_read::channel;
    match channel::sweep_stale(&channel::runtime_dir(coven_home)) {
        Ok(0) => {}
        Ok(removed) => append_daemon_recovery_log(
            coven_home,
            &format!("removed {removed} stale scoped read channel(s)"),
        ),
        Err(error) => append_daemon_recovery_log(
            coven_home,
            &format!("could not sweep stale scoped read channels: {error:#}"),
        ),
    }
}

/// Remove the scoped launch folders a previous daemon left in the system's
/// temporary folder (#1607). Each can hold the harness's transcripts. Only a
/// folder positively identified as this home's, with no live owner, is
/// removed, within a bounded budget; anything else is retained and counted.
/// Never fatal to startup.
#[cfg(unix)]
pub(crate) fn recover_stale_scoped_launch_folders(coven_home: &Path) {
    use crate::automations::scoped_read::launch_reaper;
    match launch_reaper::reap_stale(coven_home) {
        Ok(report) if report.is_quiet() => {}
        Ok(report) => append_daemon_recovery_log(coven_home, &report.to_string()),
        Err(error) => append_daemon_recovery_log(
            coven_home,
            &format!("could not sweep stale scoped launch folders: {error:#}"),
        ),
    }
}

/// Unmount AFS mounts whose owning daemon is gone (DESIGN.md §7).
///
/// Never fatal to startup. A mount we cannot reclaim is a stale mount point,
/// which is untidy; refusing to boot over it would take the whole daemon down
/// for a session nobody asked about. Deltas are left alone either way —
/// unreviewed work is not garbage.
pub(super) fn recover_orphaned_afs_mounts(coven_home: &Path) {
    let reclaimed = crate::afs_mount::sweep_orphans(coven_home);
    if !reclaimed.is_empty() {
        append_daemon_recovery_log(
            coven_home,
            &format!("unmounted orphaned afs sessions: {}", reclaimed.join(", ")),
        );
    }
}

/// TTL before a `created` row with no live owner is declared dead (#342).
/// Generous on purpose: `coven run` writes the store directly, so a launch
/// can be legitimately mid-registration while the daemon boots or serves —
/// so the sweep checks direct ownership in addition to age.
pub const STALE_CREATED_TTL_SECS: i64 = 600;

/// Companion to [`recover_orphaned_sessions`] for the other unowned state:
/// rows a dead `coven run` left in `created` (registered, never launched —
/// fork exhaustion, missing adapter, crash). Nothing owns such a row, so no
/// exit path will ever fail it. A live direct owner still wins after the TTL.
pub fn recover_stale_created_sessions(coven_home: &Path, updated_at: &str) -> Result<usize> {
    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    let cutoff =
        (UtcTime::now() - jiff::SignedDuration::from_secs(STALE_CREATED_TTL_SECS)).nanos_z();
    crate::store::mark_stale_created_sessions_failed(&conn, &cutoff, updated_at)
}

pub fn write_status(coven_home: &Path, status: &DaemonStatus) -> Result<()> {
    #[cfg(windows)]
    {
        write_windows_status(
            coven_home,
            status,
            std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR"),
            std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID"),
            std::env::var_os("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT"),
        )
    }
    #[cfg(not(windows))]
    {
        ensure_private_coven_home(coven_home)?;
        let json =
            serde_json::to_string_pretty(status).context("failed to serialize daemon status")?;
        let status_path = daemon_status_path(coven_home);
        std::fs::write(&status_path, format!("{json}\n"))
            .context("failed to write daemon status")?;
        #[cfg(unix)]
        std::fs::set_permissions(&status_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| {
                format!(
                    "failed to set daemon status permissions {}",
                    status_path.display()
                )
            })?;
        Ok(())
    }
}

#[cfg(windows)]
pub(super) fn write_windows_status(
    coven_home: &Path,
    status: &DaemonStatus,
    configured_staging_directory: Option<std::ffi::OsString>,
    configured_supervisor_sid: Option<std::ffi::OsString>,
    configured_bootstrap_root: Option<std::ffi::OsString>,
) -> Result<()> {
    let staging_directory =
        resolve_windows_status_staging_directory(coven_home, configured_staging_directory)?;
    if windows_status_write_requires_private_home(coven_home, &staging_directory) {
        ensure_private_coven_home(coven_home)?;
    } else {
        validate_windows_external_status_configuration(
            coven_home,
            &staging_directory,
            configured_supervisor_sid,
            configured_bootstrap_root,
        )?;
    }
    let json = serde_json::to_string_pretty(status).context("failed to serialize daemon status")?;
    coven_client::write_owner_only_windows_daemon_status_with_staging(
        coven_home,
        &staging_directory,
        json.as_bytes(),
    )
    .map_err(anyhow::Error::new)
}

#[cfg(any(windows, test))]
pub(super) fn is_windows_access_allowed_ace_type(ace_type: u8) -> bool {
    ace_type == 0
}

#[cfg(any(windows, test))]
pub(super) fn same_windows_volume_name(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(windows)]
pub(super) fn windows_volume_name(path: &Path) -> Result<std::ffi::OsString> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };

    const MAX_WINDOWS_PATH_CHARS: usize = 32_768;
    let encoded: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut mount_point = vec![0_u16; MAX_WINDOWS_PATH_CHARS];
    if unsafe {
        GetVolumePathNameW(
            encoded.as_ptr(),
            mount_point.as_mut_ptr(),
            mount_point.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to resolve volume for {}", path.display()));
    }
    let mount_point_length = mount_point
        .iter()
        .position(|value| *value == 0)
        .context("Windows volume mount point was not terminated")?;
    mount_point.truncate(mount_point_length + 1);
    let mut volume_name = vec![0_u16; MAX_WINDOWS_PATH_CHARS];
    if unsafe {
        GetVolumeNameForVolumeMountPointW(
            mount_point.as_ptr(),
            volume_name.as_mut_ptr(),
            volume_name.len() as u32,
        )
    } == 0
    {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("failed to identify volume for {}", path.display()));
    }
    let volume_name_length = volume_name
        .iter()
        .position(|value| *value == 0)
        .context("Windows volume name was not terminated")?;
    Ok(std::ffi::OsString::from_wide(
        &volume_name[..volume_name_length],
    ))
}

#[cfg(windows)]
pub(super) fn ensure_same_windows_status_volume(
    coven_home: &Path,
    staging_directory: &Path,
) -> Result<()> {
    let home_volume = windows_volume_name(coven_home)?;
    let staging_volume = windows_volume_name(staging_directory)?;
    if !same_windows_volume_name(&home_volume, &staging_volume) {
        anyhow::bail!("COVEN_WINDOWS_STATUS_STAGING_DIR must be on the same volume as COVEN_HOME");
    }
    Ok(())
}

#[cfg(any(windows, test))]
pub(super) fn windows_status_write_requires_private_home(
    coven_home: &Path,
    staging_directory: &Path,
) -> bool {
    if coven_home == staging_directory {
        return true;
    }
    #[cfg(windows)]
    {
        match (
            std::fs::canonicalize(coven_home),
            std::fs::canonicalize(staging_directory),
        ) {
            (Ok(coven_home), Ok(staging_directory)) => coven_home == staging_directory,
            _ => false,
        }
    }
    #[cfg(not(windows))]
    false
}

#[cfg(windows)]
pub(super) fn resolve_windows_status_staging_directory(
    coven_home: &Path,
    configured: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    let Some(configured) = configured.filter(|value| !value.is_empty()) else {
        return Ok(coven_home.to_path_buf());
    };
    let staging_directory = PathBuf::from(configured);
    if !staging_directory.is_absolute() {
        anyhow::bail!("COVEN_WINDOWS_STATUS_STAGING_DIR must be absolute");
    }
    Ok(staging_directory)
}

pub(crate) fn ensure_windows_supervised_or_private_coven_home(coven_home: &Path) -> Result<()> {
    #[cfg(windows)]
    if std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR").is_some() {
        validate_windows_external_status_environment(coven_home)?;
        return Ok(());
    }
    ensure_private_coven_home(coven_home)
}

#[cfg(windows)]
pub(super) fn validate_windows_external_status_environment(coven_home: &Path) -> Result<PathBuf> {
    let staging_directory = resolve_windows_status_staging_directory(
        coven_home,
        std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_DIR"),
    )?;
    if windows_status_write_requires_private_home(coven_home, &staging_directory) {
        ensure_private_coven_home(coven_home)?;
        return Ok(staging_directory);
    }
    validate_windows_external_status_configuration(
        coven_home,
        &staging_directory,
        std::env::var_os("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID"),
        std::env::var_os("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT"),
    )?;
    Ok(staging_directory)
}

#[cfg(windows)]
pub(super) fn validate_windows_external_status_configuration(
    coven_home: &Path,
    staging_directory: &Path,
    configured_supervisor_sid: Option<std::ffi::OsString>,
    configured_bootstrap_root: Option<std::ffi::OsString>,
) -> Result<()> {
    ensure_same_windows_status_volume(coven_home, staging_directory)?;
    let supervisor_sid = configured_supervisor_sid
        .filter(|value| !value.is_empty())
        .context("COVEN_WINDOWS_STATUS_STAGING_SUPERVISOR_SID is required with external staging")?;
    let bootstrap_root = configured_bootstrap_root
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .context("OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT is required with external staging")?;
    validate_windows_supervised_status_directory(&bootstrap_root, &supervisor_sid, false, true)?;
    let bootstrap_root = std::fs::canonicalize(&bootstrap_root)
        .context("failed to resolve supervised Windows bootstrap root")?;
    for (label, path) in [
        ("COVEN_HOME", coven_home),
        ("COVEN_WINDOWS_STATUS_STAGING_DIR", staging_directory),
    ] {
        let path = std::fs::canonicalize(path)
            .with_context(|| format!("failed to resolve supervised {label}"))?;
        if !path.starts_with(&bootstrap_root) || path == bootstrap_root {
            anyhow::bail!("{label} must be contained below OPENCOVEN_WINDOWS_BOOTSTRAP_ROOT");
        }
    }
    validate_windows_supervised_status_directory(coven_home, &supervisor_sid, false, false)?;
    validate_windows_supervised_status_directory(staging_directory, &supervisor_sid, true, true)?;
    Ok(())
}

#[cfg(windows)]
pub(super) fn validate_windows_supervised_status_directory(
    path: &Path,
    supervisor_sid: &std::ffi::OsStr,
    staging: bool,
    require_protected: bool,
) -> Result<()> {
    use std::{mem::size_of, os::windows::ffi::OsStrExt};
    use windows_sys::Win32::Security::{
        AclSizeInformation,
        Authorization::{ConvertStringSidToSidW, GetNamedSecurityInfoW, SE_FILE_OBJECT},
        EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl, ACCESS_ALLOWED_ACE,
        ACE_HEADER, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
        SE_DACL_PROTECTED,
    };

    let metadata = std::fs::symlink_metadata(path).with_context(|| {
        format!(
            "failed to inspect supervised status directory {}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        anyhow::bail!(
            "refusing to use supervised status directory {}: path is not a real directory",
            path.display()
        );
    }
    let encoded: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut owner = std::ptr::null_mut();
    let mut dacl = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            encoded.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        anyhow::bail!(
            "failed to inspect supervised status directory security {}: Windows error {status}",
            path.display()
        );
    }
    let _descriptor = WindowsLocalAllocation(descriptor);
    let current = current_windows_user_sid()?;
    if owner.is_null() || dacl.is_null() || unsafe { EqualSid(owner, current.as_ptr()) } == 0 {
        anyhow::bail!(
            "refusing to use supervised status directory {}: owner or DACL is not trusted",
            path.display()
        );
    }
    let mut control = 0;
    let mut revision = 0;
    if unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) } == 0 {
        return Err(std::io::Error::last_os_error())
            .context("failed to inspect supervised status directory DACL control");
    }
    let protected = control & SE_DACL_PROTECTED != 0;
    if require_protected && !protected {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL is not protected",
            path.display()
        );
    }
    if !protected {
        let parent = path
            .parent()
            .context("inherited supervised status directory has no parent security boundary")?;
        if parent == path {
            anyhow::bail!("inherited supervised status directory reached its filesystem root");
        }
        validate_windows_supervised_status_directory(parent, supervisor_sid, false, false)?;
    }

    let convert_sid = |value: &std::ffi::OsStr, label: &str| -> Result<WindowsLocalAllocation> {
        let encoded: Vec<u16> = value.encode_wide().chain(std::iter::once(0)).collect();
        let mut sid = std::ptr::null_mut();
        if unsafe { ConvertStringSidToSidW(encoded.as_ptr(), &mut sid) } == 0 {
            return Err(std::io::Error::last_os_error())
                .with_context(|| format!("failed to parse {label} SID"));
        }
        Ok(WindowsLocalAllocation(sid))
    };
    let system = convert_sid(std::ffi::OsStr::new("S-1-5-18"), "SYSTEM")?;
    let administrators = convert_sid(std::ffi::OsStr::new("S-1-5-32-544"), "Administrators")?;
    let supervisor = convert_sid(supervisor_sid, "status supervisor")?;
    let owner_rights = convert_sid(std::ffi::OsStr::new("S-1-3-4"), "Owner Rights")?;
    const DIRECTORY_FLAGS: u8 = 0x01 | 0x02;
    const CHILD_FILE_ONLY_FLAGS: u8 = 0x01 | 0x08;
    const INHERITED_ACE: u8 = 0x10;
    const FILE_ALL_ACCESS: u32 = 0x001f01ff;
    const FILE_MODIFY_ACCESS: u32 = 0x001301bf;
    const READ_CONTROL: u32 = 0x00020000;
    let directory_flags = DIRECTORY_FLAGS | if protected { 0 } else { INHERITED_ACE };
    let mut expected = vec![
        (system.0, FILE_ALL_ACCESS, directory_flags, false),
        (administrators.0, FILE_ALL_ACCESS, directory_flags, false),
        (supervisor.0, FILE_ALL_ACCESS, directory_flags, false),
        (
            current.as_ptr().cast(),
            FILE_MODIFY_ACCESS,
            directory_flags,
            false,
        ),
        (owner_rights.0, READ_CONTROL, directory_flags, false),
    ];
    if staging {
        expected.push((
            current.as_ptr().cast(),
            FILE_ALL_ACCESS,
            CHILD_FILE_ONLY_FLAGS,
            false,
        ));
    }
    let mut acl = ACL_SIZE_INFORMATION::default();
    if unsafe {
        GetAclInformation(
            dacl,
            (&mut acl as *mut ACL_SIZE_INFORMATION).cast(),
            size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    } == 0
        || acl.AceCount as usize != expected.len()
    {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL entry count is not exact",
            path.display()
        );
    }
    for index in 0..acl.AceCount {
        let mut entry = std::ptr::null_mut();
        if unsafe { GetAce(dacl, index, &mut entry) } == 0 || entry.is_null() {
            return Err(std::io::Error::last_os_error())
                .context("failed to inspect supervised status directory DACL");
        }
        let header = unsafe { &*entry.cast::<ACE_HEADER>() };
        if !is_windows_access_allowed_ace_type(header.AceType)
            || usize::from(header.AceSize) < size_of::<ACCESS_ALLOWED_ACE>()
        {
            anyhow::bail!(
                "refusing to use supervised status directory {}: DACL entry is not allow-only",
                path.display()
            );
        }
        let ace = unsafe { &*entry.cast::<ACCESS_ALLOWED_ACE>() };
        let ace_sid = (&ace.SidStart as *const u32).cast_mut().cast();
        let Some(expected_entry) = expected.iter_mut().find(|candidate| {
            !candidate.3
                && candidate.1 == ace.Mask
                && candidate.2 == ace.Header.AceFlags
                && unsafe { EqualSid(candidate.0, ace_sid) } != 0
        }) else {
            anyhow::bail!(
                "refusing to use supervised status directory {}: DACL entry is not trusted",
                path.display()
            );
        };
        expected_entry.3 = true;
    }
    if expected.iter().any(|entry| !entry.3) {
        anyhow::bail!(
            "refusing to use supervised status directory {}: DACL entry is missing",
            path.display()
        );
    }
    Ok(())
}

pub fn read_status(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    #[cfg(windows)]
    {
        let Some(json) = coven_client::read_windows_daemon_status_for_lifecycle(coven_home)
            .map_err(windows_status_read_error)?
        else {
            return Ok(None);
        };
        let status = parse_daemon_status(&json)?;
        Ok(Some(status))
    }

    #[cfg(not(windows))]
    {
        let path = daemon_status_path(coven_home);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to open daemon status {}", path.display()))
            }
        };
        let json = read_bounded_daemon_status(file).map_err(|error| {
            anyhow::anyhow!("failed to read daemon status {}: {error:#}", path.display())
        })?;
        let status = parse_daemon_status(&json)?;
        Ok(Some(status))
    }
}

pub(super) fn read_status_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    deadline.remaining("reading Coven daemon lifecycle status")?;
    #[cfg(windows)]
    {
        let Some(json) = coven_client::read_windows_daemon_status_for_lifecycle_until(
            coven_home,
            deadline.instant,
        )
        .map_err(windows_status_read_error)?
        else {
            return Ok(None);
        };
        let status = parse_daemon_status(&json)?;
        deadline.remaining("parsing Coven daemon lifecycle status")?;
        Ok(Some(status))
    }
    #[cfg(not(windows))]
    {
        let status = read_status(coven_home)?;
        deadline.remaining("reading Coven daemon lifecycle status")?;
        Ok(status)
    }
}

#[cfg(windows)]
pub(super) fn windows_status_read_error(error: coven_client::ClientError) -> anyhow::Error {
    match error {
        coven_client::ClientError::InvalidJson(source) => {
            anyhow::Error::new(DaemonStatusParseError {
                source,
                process_creation_time_present: false,
            })
        }
        error => anyhow::Error::new(error),
    }
}

pub(super) fn parse_daemon_status(serialized: &str) -> Result<DaemonStatus> {
    let process_creation_time_present = serde_json::from_str::<serde_json::Value>(serialized)
        .ok()
        .and_then(|value| {
            value
                .as_object()
                .map(|object| object.contains_key("processCreationTime"))
        })
        .unwrap_or(false);
    serde_json::from_str(serialized).map_err(|source| {
        anyhow::Error::new(DaemonStatusParseError {
            source,
            process_creation_time_present,
        })
    })
}

pub(crate) fn read_status_synchronized(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    let _lock = acquire_daemon_lifecycle_lock(coven_home)?;
    read_status(coven_home)
}

#[cfg(not(windows))]
pub(super) fn read_bounded_daemon_status(file: std::fs::File) -> Result<String> {
    let size = file
        .metadata()
        .context("failed to inspect daemon status size")?
        .len();
    if size > MAX_DAEMON_STATUS_BYTES as u64 {
        anyhow::bail!("daemon status exceeded the {MAX_DAEMON_STATUS_BYTES}-byte limit");
    }
    let capacity = usize::try_from(size).context("daemon status size was not representable")?;
    let mut bytes = Vec::with_capacity(capacity);
    file.take((MAX_DAEMON_STATUS_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .context("failed to read bounded daemon status")?;
    if bytes.len() > MAX_DAEMON_STATUS_BYTES {
        anyhow::bail!("daemon status exceeded the {MAX_DAEMON_STATUS_BYTES}-byte limit");
    }
    String::from_utf8(bytes).context("daemon status was not valid UTF-8")
}

pub fn clear_status(coven_home: &Path) -> Result<bool> {
    let path = daemon_status_path(coven_home);
    if !path.exists() {
        return Ok(false);
    }

    std::fs::remove_file(&path)
        .with_context(|| format!("failed to remove daemon status {}", path.display()))?;
    Ok(true)
}

pub fn stop_background_server(coven_home: &Path) -> Result<bool> {
    let deadline = LifecycleOperation::Stop.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    stop_background_server_with_controller_until(&coven_home, &SystemDaemonStopController, deadline)
}

pub fn restart_background_server(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
) -> Result<(bool, DaemonStatus)> {
    let deadline = LifecycleOperation::Restart.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    restart_background_server_with_controllers_until(
        &coven_home,
        current_exe,
        started_at,
        &SystemDaemonStopController,
        &SystemDaemonStartController::default(),
        deadline,
    )
}

pub(super) fn restart_background_server_with_controllers_until(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    stop_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
    deadline: LifecycleDeadline,
) -> Result<(bool, DaemonStatus)> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let was_running =
        stop_background_server_with_controller_until(&coven_home, stop_controller, deadline)?;
    deadline.remaining("starting Coven daemon")?;
    let launched = start_with_budget_observation(
        start_controller,
        &coven_home,
        current_exe,
        started_at,
        deadline,
    )?;
    let Some(status) =
        start_controller.wait_for_running_daemon(&coven_home, &launched, deadline)?
    else {
        anyhow::bail!(
            "started Coven daemon pid {} but its socket did not become ready",
            launched.pid
        );
    };
    deadline.remaining("completing Coven daemon restart")?;
    #[cfg(unix)]
    run_optional_lifecycle_diagnostic(deadline, move |deadline| {
        report_unreachable_duplicate_daemons(coven_home, status.pid, deadline);
    });
    Ok((was_running, status))
}

pub fn background_server_status(coven_home: &Path) -> Result<Option<DaemonStatusState>> {
    background_server_status_locked_with_controller(coven_home, &SystemDaemonStopController)
}

pub(super) fn background_server_status_locked_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<Option<DaemonStatusState>> {
    let deadline = LifecycleOperation::Status.deadline()?;
    deadline.remaining("resolving Coven daemon profile")?;
    let coven_home = canonical_lifecycle_home(coven_home)?;
    let _lock = acquire_daemon_lifecycle_lock_until(&coven_home, deadline)?;
    background_server_status_with_controller_until(&coven_home, controller, deadline)
}

pub(super) trait DaemonStopController {
    fn stop_verified_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome>;
    fn recorded_process_state(&self, status: &DaemonStatus) -> Result<RecordedProcessState>;
    fn status_matches_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<bool>;
    fn authenticated_running_status(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        self.status_matches_running_daemon(coven_home, status, deadline)
            .map(|matches| matches.then(|| status.clone()))
    }
    fn status_from_default_socket(
        &self,
        coven_home: &Path,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        let _ = coven_home;
        let _ = deadline;
        Ok(None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VerifiedStopOutcome {
    Unverified,
    Exited,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RecordedProcessState {
    Gone,
    Matching,
    #[cfg(any(windows, test))]
    Mismatched,
    Unverifiable,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum LifecycleOperation {
    Start,
    Restart,
    Stop,
    Status,
}

impl LifecycleOperation {
    pub(super) fn deadline(self) -> Result<LifecycleDeadline> {
        self.deadline_at(Instant::now())
    }

    pub(super) fn deadline_at(self, started: Instant) -> Result<LifecycleDeadline> {
        let timeout = match self {
            Self::Start | Self::Restart => DAEMON_STARTUP_TIMEOUT,
            Self::Stop | Self::Status => DAEMON_LIFECYCLE_TIMEOUT,
        };
        LifecycleDeadline::after_at(started, timeout)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct LifecycleDeadline {
    pub(super) instant: Instant,
}

impl LifecycleDeadline {
    #[cfg(test)]
    pub(super) fn after(timeout: Duration) -> Result<Self> {
        Self::after_at(Instant::now(), timeout)
    }

    pub(super) fn after_at(started: Instant, timeout: Duration) -> Result<Self> {
        let instant = started
            .checked_add(timeout)
            .context("daemon lifecycle deadline overflowed")?;
        Ok(Self { instant })
    }

    #[cfg(test)]
    pub(super) fn from_instant(instant: Instant) -> Self {
        Self { instant }
    }

    pub(super) fn remaining(self, phase: &'static str) -> Result<Duration> {
        self.remaining_at(Instant::now(), phase)
    }

    pub(super) fn remaining_at(self, now: Instant, phase: &'static str) -> Result<Duration> {
        self.instant
            .checked_duration_since(now)
            .filter(|remaining| !remaining.is_zero())
            .ok_or_else(|| anyhow::anyhow!("timed out {phase}"))
    }
}

#[cfg(any(windows, test))]
pub(super) fn recorded_windows_process_state(
    status: &DaemonStatus,
    live_creation_time: Option<u64>,
) -> RecordedProcessState {
    let Some(live_creation_time) = live_creation_time else {
        return RecordedProcessState::Gone;
    };
    match status.process_creation_time {
        Some(recorded) if recorded.get() == live_creation_time => RecordedProcessState::Matching,
        Some(_) => RecordedProcessState::Mismatched,
        None => RecordedProcessState::Unverifiable,
    }
}

pub(super) struct SystemDaemonStopController;

pub(super) trait DaemonStartController {
    fn start_background_server(
        &self,
        coven_home: &Path,
        current_exe: &Path,
        started_at: String,
    ) -> Result<DaemonStatus>;
    fn wait_for_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>>;
}

#[derive(Default)]
pub(super) struct SystemDaemonStartController {
    #[cfg(any(windows, test))]
    pub(super) child: Mutex<Option<std::process::Child>>,
}

#[cfg(any(unix, windows, test))]
pub(super) const STARTUP_HEALTH_TIMEOUT_GUIDANCE: &str =
    "timed out waiting for Coven daemon startup health; check `coven daemon status` before attempting another start";

impl SystemDaemonStartController {
    #[cfg(any(windows, test))]
    pub(super) fn child_observation(&self) -> String {
        let Ok(mut child) = self.child.lock() else {
            return "child=observation-lock-poisoned".to_owned();
        };
        let Some(child) = child.as_mut() else {
            return "child=not-retained".to_owned();
        };
        match child.try_wait() {
            Ok(Some(status)) => match status.code() {
                Some(code) => format!("child=exited code={code}"),
                None => "child=exited-without-code".to_owned(),
            },
            Ok(None) => "child=still-running".to_owned(),
            Err(error) => format!("child=observation-error kind={:?}", error.kind()),
        }
    }

    /// The startup health wait that `wait_for_running_daemon` enriches with
    /// startup-failure diagnostics.
    pub(super) fn await_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(None);
            }
            loop {
                let remaining = deadline
                    .remaining("waiting for Coven daemon startup health")
                    .context(STARTUP_HEALTH_TIMEOUT_GUIDANCE)?;
                if let Some(live) = unix_authenticated_daemon_status(coven_home, status, remaining)?
                {
                    return Ok(Some(live));
                }
                let remaining = deadline
                    .remaining("waiting for Coven daemon startup health")
                    .context(STARTUP_HEALTH_TIMEOUT_GUIDANCE)?;
                std::thread::sleep(remaining.min(Duration::from_millis(50)));
            }
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            wait_for_windows_running_daemon_with_identity_probe_until(
                status,
                deadline,
                |pipe_name, deadline| {
                    Ok(daemon_status_from_windows_pipe_until(pipe_name, deadline)?
                        .and_then(|live| resolved_windows_daemon_status(status, &live)))
                },
            )
            .map(Some)
            .with_context(|| self.child_observation())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(Some(status.clone()))
        }
    }
}

impl DaemonStartController for SystemDaemonStartController {
    fn start_background_server(
        &self,
        coven_home: &Path,
        current_exe: &Path,
        started_at: String,
    ) -> Result<DaemonStatus> {
        #[cfg(not(windows))]
        {
            start_background_server(coven_home, current_exe, started_at)
        }
        #[cfg(windows)]
        {
            prevent_background_server_stdio_handle_leaks()?;
            start_background_server_with_spawn(coven_home, current_exe, started_at, |spec| {
                let child = background_server_command(spec).spawn().with_context(|| {
                    format!("failed to start Coven daemon {}", spec.program.display())
                })?;
                let pid = child.id();
                *self
                    .child
                    .lock()
                    .map_err(|_| anyhow::anyhow!("startup child observation lock poisoned"))? =
                    Some(child);
                Ok(pid)
            })
        }
    }

    fn wait_for_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        let diagnostics = startup_failure::Observer::start(coven_home, status, deadline);
        let result = self.await_running_daemon(coven_home, status, deadline);
        diagnostics.enrich(result, deadline)
    }
}

#[cfg(test)]
pub(super) fn wait_for_windows_running_daemon_with_probe<P>(
    status: &DaemonStatus,
    timeout: Duration,
    probe: P,
) -> Result<bool>
where
    P: FnMut(&str, u32, Duration) -> Result<bool>,
{
    let deadline = LifecycleDeadline::after(timeout)?;
    wait_for_windows_running_daemon_with_probe_until(status, deadline, probe)
}

#[cfg(test)]
pub(super) fn wait_for_windows_running_daemon_with_probe_until<P>(
    status: &DaemonStatus,
    deadline: LifecycleDeadline,
    mut probe: P,
) -> Result<bool>
where
    P: FnMut(&str, u32, Duration) -> Result<bool>,
{
    wait_for_windows_running_daemon_with_identity_probe_until(
        status,
        deadline,
        |pipe_name, deadline| {
            probe(
                pipe_name,
                status.pid,
                deadline.remaining("waiting for Coven daemon startup health")?,
            )
            .map(|matches| matches.then(|| status.clone()))
        },
    )
    .map(|_| true)
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy)]
pub(super) enum WindowsStartupReadinessPhase {
    NotProbed,
    UnavailableOrUnmatchedHealth,
    ConnectTimeout,
    NoResponseBytes,
}

#[cfg(any(windows, test))]
impl WindowsStartupReadinessPhase {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::NotProbed => "not-probed",
            Self::UnavailableOrUnmatchedHealth => "unavailable-or-unmatched-health",
            Self::ConnectTimeout => "connect-timeout",
            Self::NoResponseBytes => "no-response-bytes",
        }
    }
}

#[cfg(any(windows, test))]
pub(super) fn wait_for_windows_running_daemon_with_identity_probe_until<P>(
    status: &DaemonStatus,
    deadline: LifecycleDeadline,
    mut probe: P,
) -> Result<DaemonStatus>
where
    P: FnMut(&str, LifecycleDeadline) -> Result<Option<DaemonStatus>>,
{
    let mut last_phase = WindowsStartupReadinessPhase::NotProbed;
    loop {
        let probe_started = Instant::now();
        let probe_timeout = deadline
            .remaining_at(probe_started, "waiting for Coven daemon startup health")
            .with_context(|| {
                format!(
                    "timed out waiting for Coven daemon startup health; last_readiness={}; check `coven daemon status` before attempting another start",
                    last_phase.label()
                )
            })?
            .min(WINDOWS_STARTUP_HEALTH_PROBE_SLICE);
        let probe_deadline = LifecycleDeadline {
            instant: probe_started
                .checked_add(probe_timeout)
                .context("Windows daemon startup probe deadline overflowed")?,
        };
        // Startup may precede pipe creation or the accept loop. Bound both
        // connect and silent-response probes within the outer lifecycle deadline.
        match probe(&status.socket, probe_deadline) {
            Ok(Some(live)) => return Ok(live),
            Ok(None) => last_phase = WindowsStartupReadinessPhase::UnavailableOrUnmatchedHealth,
            Err(error) => match windows_startup_pending_phase(&error) {
                Some(phase) => last_phase = phase,
                None => return Err(error),
            },
        }
        let remaining = deadline
            .remaining("waiting for Coven daemon startup health")
            .with_context(|| {
                format!(
                    "timed out waiting for Coven daemon startup health; last_readiness={}; check `coven daemon status` before attempting another start",
                    last_phase.label()
                )
            })?;
        std::thread::sleep(remaining.min(Duration::from_millis(50)));
    }
}

/// Retry only known startup transport timeouts, never identity or protocol errors.
#[cfg(any(windows, test))]
pub(super) fn windows_startup_pending_phase(
    error: &anyhow::Error,
) -> Option<WindowsStartupReadinessPhase> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<coven_client::ClientError>()
            .and_then(|error| match error {
                coven_client::ClientError::InvalidHttpResponse(message)
                    if message == coven_client::EMPTY_RESPONSE_TIMEOUT_MESSAGE =>
                {
                    Some(WindowsStartupReadinessPhase::NoResponseBytes)
                }
                coven_client::ClientError::Io { operation, source }
                    if *operation == coven_client::WINDOWS_CONNECT_OPERATION
                        && source.kind() == std::io::ErrorKind::TimedOut =>
                {
                    Some(WindowsStartupReadinessPhase::ConnectTimeout)
                }
                _ => None,
            })
    })
}

impl DaemonStopController for SystemDaemonStopController {
    fn stop_verified_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<VerifiedStopOutcome> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(VerifiedStopOutcome::Unverified);
            }
            let expected = coven_client::LifecycleDaemonStatus {
                pid: status.pid,
                started_at: status.started_at.clone(),
                socket: status.socket.clone(),
            };
            Ok(
                match coven_client::shutdown_unix_daemon(
                    coven_home,
                    &expected,
                    deadline.remaining("authenticating and stopping Coven daemon")?,
                )
                .map_err(anyhow::Error::new)?
                {
                    coven_client::UnixDaemonShutdown::Unavailable
                    | coven_client::UnixDaemonShutdown::IdentityMismatch => {
                        VerifiedStopOutcome::Unverified
                    }
                    coven_client::UnixDaemonShutdown::Exited => VerifiedStopOutcome::Exited,
                    coven_client::UnixDaemonShutdown::TimedOut => VerifiedStopOutcome::TimedOut,
                },
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            let Some(process) = coven_client::open_windows_daemon_process_for_stop_until(
                &status.socket,
                status.pid,
                status.process_creation_time.map(|value| value.get()),
                deadline.instant,
            )
            .map_err(anyhow::Error::new)?
            else {
                return Ok(VerifiedStopOutcome::Unverified);
            };
            anyhow::ensure!(
                process.pid() == status.pid,
                "verified Windows daemon process identity changed before termination"
            );
            Ok(
                if process
                    .shutdown_and_wait_until(deadline.instant)
                    .map_err(anyhow::Error::new)?
                {
                    VerifiedStopOutcome::Exited
                } else {
                    VerifiedStopOutcome::TimedOut
                },
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(VerifiedStopOutcome::Unverified)
        }
    }

    fn recorded_process_state(&self, status: &DaemonStatus) -> Result<RecordedProcessState> {
        #[cfg(unix)]
        {
            let pid = status.pid;
            let pid = libc::pid_t::try_from(pid).context("daemon PID is outside pid_t range")?;
            if unsafe { libc::kill(pid, 0) } == 0 {
                return Ok(RecordedProcessState::Matching);
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(RecordedProcessState::Gone),
                // EPERM proves that the PID exists even though it cannot be
                // inspected or signaled by this process.
                Some(libc::EPERM) => Ok(RecordedProcessState::Unverifiable),
                _ => Err(error).with_context(|| format!("failed to inspect daemon pid {pid}")),
            }
        }
        #[cfg(windows)]
        {
            let live_creation_time = coven_client::windows_process_creation_time(status.pid)
                .map_err(anyhow::Error::new)?;
            Ok(recorded_windows_process_state(status, live_creation_time))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = status;
            Ok(RecordedProcessState::Gone)
        }
    }

    fn status_matches_running_daemon(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<bool> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(false);
            }
            unix_daemon_health_matches_status(
                coven_home,
                status,
                deadline.remaining("probing Coven daemon health")?,
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            // On Windows, probe the named pipe health endpoint.
            Ok(
                daemon_status_from_windows_pipe_until(&status.socket, deadline)?
                    .map(|live| windows_status_matches_authenticated_health(status, &live))
                    .unwrap_or(false),
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = status;
            let _ = deadline;
            Ok(true)
        }
    }

    fn status_from_default_socket(
        &self,
        coven_home: &Path,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        daemon_status_from_default_socket_until(coven_home, deadline)
    }

    fn authenticated_running_status(
        &self,
        coven_home: &Path,
        status: &DaemonStatus,
        deadline: LifecycleDeadline,
    ) -> Result<Option<DaemonStatus>> {
        #[cfg(unix)]
        {
            if !unix_status_matches_selected_home(coven_home, status) {
                return Ok(None);
            }
            unix_authenticated_daemon_status(
                coven_home,
                status,
                deadline.remaining("probing Coven daemon health")?,
            )
        }
        #[cfg(windows)]
        {
            let _ = coven_home;
            Ok(
                daemon_status_from_windows_pipe_until(&status.socket, deadline)?
                    .and_then(|live| resolved_windows_daemon_status(status, &live)),
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = coven_home;
            let _ = deadline;
            Ok(Some(status.clone()))
        }
    }
}

#[cfg(test)]
pub(super) fn stop_background_server_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<bool> {
    stop_background_server_with_controller_until(
        coven_home,
        controller,
        LifecycleDeadline::after(Duration::from_secs(2))?,
    )
}

pub(super) fn stop_background_server_with_controller_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<bool> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    deadline.remaining("reading Coven daemon lifecycle status")?;
    let status = status_for_stop_until(&coven_home, controller, deadline)?;
    let Some(mut status) = status else {
        return Ok(false);
    };

    let mut retried_recovered_status = false;
    loop {
        deadline.remaining("authenticating and stopping Coven daemon")?;
        match controller
            .stop_verified_daemon(&coven_home, &status, deadline)
            .with_context(|| {
                format!(
                    "failed to stop Coven daemon pid {}; not clearing daemon status",
                    status.pid
                )
            })? {
            VerifiedStopOutcome::Unverified => {
                deadline.remaining("checking Coven daemon process identity")?;
                let process_state = controller.recorded_process_state(&status).with_context(|| {
                    format!(
                        "could not determine whether Coven daemon pid {} is alive with the recorded process identity; not signaling or clearing daemon status",
                        status.pid
                    )
                })?;
                if matches!(
                    process_state,
                    RecordedProcessState::Matching | RecordedProcessState::Unverifiable
                ) {
                    anyhow::bail!(
                        "Coven daemon pid {} could not be verified through its socket; not signaling or clearing daemon status",
                        status.pid
                    );
                }

                let Some(recovered) =
                    recover_authenticated_status_for_stop(&coven_home, controller, deadline)?
                else {
                    break;
                };
                if retried_recovered_status {
                    anyhow::bail!(
                        "recovered Coven daemon identity changed while stopping; refusing to clear daemon status"
                    );
                }
                status = recovered;
                retried_recovered_status = true;
            }
            VerifiedStopOutcome::Exited => break,
            VerifiedStopOutcome::TimedOut => {
                anyhow::bail!(
                    "Coven daemon pid {} did not exit before the lifecycle deadline; not clearing daemon status",
                    status.pid
                );
            }
        }
    }

    clear_status_and_socket_until(&coven_home, deadline)?;
    Ok(true)
}

pub(super) fn status_for_stop_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    let read_result = read_status_until(coven_home, deadline);
    resolve_status_read_for_stop(coven_home, controller, deadline, read_result)
}

pub(super) fn resolve_status_read_for_stop(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
    read_result: Result<Option<DaemonStatus>>,
) -> Result<Option<DaemonStatus>> {
    match read_result {
        Ok(Some(status)) => Ok(Some(status)),
        Ok(None) => recover_authenticated_status_for_stop(coven_home, controller, deadline),
        Err(error) => {
            let parse_error = is_daemon_status_parse_error(&error);
            let preserve_if_unresolved =
                !parse_error || daemon_status_process_creation_time_is_malformed(&error);
            match recover_authenticated_status_for_stop(coven_home, controller, deadline)? {
                Some(status) => Ok(Some(status)),
                None if preserve_if_unresolved => Err(error),
                None => {
                    clear_status_and_socket_until(coven_home, deadline)?;
                    Ok(None)
                }
            }
        }
    }
}

pub(super) fn recover_authenticated_status_for_stop(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    deadline.remaining("recovering Coven daemon lifecycle status")?;
    let Some(candidate) = controller
        .status_from_default_socket(coven_home, deadline)
        .context("failed to authenticate the default Coven daemon socket")?
    else {
        return Ok(None);
    };
    let Some(status) = controller.authenticated_running_status(coven_home, &candidate, deadline)?
    else {
        anyhow::bail!(
            "could not authenticate the recovered Coven daemon identity; refusing to stop or start"
        );
    };
    deadline.remaining("publishing recovered Coven daemon status (before write)")?;
    write_status(coven_home, &status)?;
    deadline.remaining("publishing recovered Coven daemon status (after write)")?;
    Ok(Some(status))
}

#[cfg(test)]
pub(super) fn background_server_status_with_controller(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
) -> Result<Option<DaemonStatusState>> {
    background_server_status_with_controller_until(
        coven_home,
        controller,
        LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
    )
}

pub(super) fn background_server_status_with_controller_until(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    deadline.remaining("reading Coven daemon lifecycle status")?;
    let status = match read_status_until(&coven_home, deadline) {
        Ok(status) => status,
        Err(error) if is_daemon_status_parse_error(&error) => {
            let preserve_if_unresolved = daemon_status_process_creation_time_is_malformed(&error);
            return recover_corrupt_status_for_status_command(
                &coven_home,
                controller,
                preserve_if_unresolved.then_some(error),
                deadline,
            );
        }
        Err(error) => return Err(error),
    };
    let Some(status) = status else {
        return recover_missing_status_from_default_socket(&coven_home, controller, deadline);
    };

    if let Some(running) =
        controller.authenticated_running_status(&coven_home, &status, deadline)?
    {
        deadline.remaining("verifying Coven daemon health")?;
        if running != status {
            deadline.remaining("publishing resolved Coven daemon status")?;
            write_status(&coven_home, &running)?;
        }
        deadline.remaining("publishing resolved Coven daemon status")?;
        return Ok(Some(DaemonStatusState::Running(running)));
    }

    deadline.remaining("checking Coven daemon process identity")?;
    let process_state = controller.recorded_process_state(&status).with_context(|| {
        format!(
            "could not determine whether Coven daemon pid {} is alive with the recorded process identity; not clearing daemon status",
            status.pid
        )
    })?;
    deadline.remaining("checking Coven daemon process identity")?;
    if matches!(
        process_state,
        RecordedProcessState::Matching | RecordedProcessState::Unverifiable
    ) {
        return Ok(Some(DaemonStatusState::Stale(status)));
    }

    if let Some(recovered) =
        recover_missing_status_from_default_socket(&coven_home, controller, deadline)?
    {
        return Ok(Some(recovered));
    }

    clear_status_and_socket_until(&coven_home, deadline)?;
    Ok(None)
}

pub(super) fn recover_missing_status_from_default_socket(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let Some(status) = controller.status_from_default_socket(coven_home, deadline)? else {
        return Ok(None);
    };

    if let Some(running) = controller.authenticated_running_status(coven_home, &status, deadline)? {
        deadline.remaining("verifying recovered Coven daemon health")?;
        deadline.remaining("publishing recovered Coven daemon status (before write)")?;
        write_status(coven_home, &running)?;
        deadline.remaining("publishing recovered Coven daemon status (after write)")?;
        return Ok(Some(DaemonStatusState::Running(running)));
    }

    deadline.remaining("checking recovered Coven daemon process identity")?;
    let process_state = controller.recorded_process_state(&status).with_context(|| {
        format!(
            "could not determine whether recovered Coven daemon pid {} still has the recorded process identity",
            status.pid
        )
    })?;
    deadline.remaining("checking recovered Coven daemon process identity")?;
    if matches!(
        process_state,
        RecordedProcessState::Matching | RecordedProcessState::Unverifiable
    ) {
        return Ok(Some(DaemonStatusState::Stale(status)));
    }

    Ok(None)
}

#[cfg(test)]
pub(super) fn ensure_background_server_with_controllers(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    status_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
) -> Result<DaemonStatus> {
    ensure_background_server_with_controllers_until(
        coven_home,
        current_exe,
        started_at,
        status_controller,
        start_controller,
        LifecycleOperation::Start.deadline()?,
    )
}

pub(super) fn ensure_background_server_with_controllers_until(
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    status_controller: &dyn DaemonStopController,
    start_controller: &dyn DaemonStartController,
    deadline: LifecycleDeadline,
) -> Result<DaemonStatus> {
    let coven_home = canonical_lifecycle_home(coven_home)?;
    match background_server_status_with_controller_until(&coven_home, status_controller, deadline)?
    {
        Some(DaemonStatusState::Running(status)) => Ok(status),
        Some(DaemonStatusState::Stale(status)) => anyhow::bail!(
            "Coven daemon pid {} is recorded but unreachable; run `coven daemon restart`",
            status.pid
        ),
        None => {
            deadline.remaining("starting Coven daemon")?;
            let launched = start_with_budget_observation(
                start_controller,
                &coven_home,
                current_exe,
                started_at,
                deadline,
            )?;
            deadline.remaining("waiting for Coven daemon startup health")?;
            let Some(status) =
                start_controller.wait_for_running_daemon(&coven_home, &launched, deadline)?
            else {
                anyhow::bail!(
                    "started Coven daemon pid {} but its socket did not become ready",
                    launched.pid
                )
            };
            deadline.remaining("completing Coven daemon startup")?;
            Ok(status)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum StartupSpawnPhase {
    Before,
    After,
}

pub(super) fn format_startup_budget(
    phase: StartupSpawnPhase,
    deadline: LifecycleDeadline,
    observed: Instant,
) -> String {
    let phase = match phase {
        StartupSpawnPhase::Before => "before-spawn",
        StartupSpawnPhase::After => "after-spawn",
    };
    format!(
        "startup_budget phase={phase} remaining_ms={}",
        deadline
            .instant
            .saturating_duration_since(observed)
            .as_millis()
    )
}

pub(super) fn start_with_budget_observation(
    controller: &dyn DaemonStartController,
    coven_home: &Path,
    current_exe: &Path,
    started_at: String,
    deadline: LifecycleDeadline,
) -> Result<DaemonStatus> {
    let before = Instant::now();
    let result = controller.start_background_server(coven_home, current_exe, started_at);
    let after = Instant::now();
    let observations = [
        (StartupSpawnPhase::Before, before),
        (StartupSpawnPhase::After, after),
    ];
    let diagnostics = record_startup_budget_observations(coven_home, deadline, observations);
    result.and_then(|status| diagnostics.map(|()| status))
}

pub(super) fn record_startup_budget_observations(
    coven_home: &Path,
    deadline: LifecycleDeadline,
    observations: [(StartupSpawnPhase, Instant); 2],
) -> Result<()> {
    const PHASE: &str = "recording startup budget observations";
    deadline.remaining(PHASE)?;
    let home = coven_home.to_path_buf();
    let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
    // Logging can wait on a mutex or filesystem. Only the remaining original
    // lifecycle budget may be spent waiting for this diagnostic worker.
    let _worker = std::thread::Builder::new()
        .name("coven-startup-diagnostics".to_owned())
        .spawn(move || {
            for (phase, observed) in observations {
                if Instant::now() >= deadline.instant {
                    break;
                }
                append_daemon_recovery_log(
                    &home,
                    &format_startup_budget(phase, deadline, observed),
                );
            }
            let _ = finished_tx.send(());
        })
        .context("starting startup budget diagnostic worker")?;
    finished_rx
        .recv_timeout(deadline.remaining(PHASE)?)
        .map_err(|error| match error {
            std::sync::mpsc::RecvTimeoutError::Timeout => anyhow::anyhow!("timed out {PHASE}"),
            std::sync::mpsc::RecvTimeoutError::Disconnected => {
                anyhow::anyhow!("startup budget diagnostic worker disconnected")
            }
        })
}

pub(super) fn is_daemon_status_parse_error(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<serde_json::Error>().is_some()
            || cause.downcast_ref::<DaemonStatusParseError>().is_some()
    })
}

pub(super) fn daemon_status_process_creation_time_is_malformed(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<DaemonStatusParseError>()
            .is_some_and(|error| error.process_creation_time_present)
    })
}

pub(super) fn recover_corrupt_status_for_status_command(
    coven_home: &Path,
    controller: &dyn DaemonStopController,
    unresolved_error: Option<anyhow::Error>,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatusState>> {
    let recovered = match controller.status_from_default_socket(coven_home, deadline) {
        Ok(Some(status)) => {
            controller.authenticated_running_status(coven_home, &status, deadline)?
        }
        Ok(None) | Err(_) => None,
    };
    if let Some(status) = recovered {
        deadline.remaining("verifying recovered Coven daemon health")?;
        deadline.remaining("publishing recovered Coven daemon status (before write)")?;
        write_status(coven_home, &status)?;
        deadline.remaining("publishing recovered Coven daemon status (after write)")?;
        return Ok(Some(DaemonStatusState::Running(status)));
    }
    if let Some(error) = unresolved_error {
        Err(error)
    } else {
        clear_status_and_socket_until(coven_home, deadline)?;
        Ok(None)
    }
}

pub(super) fn clear_status_and_socket(coven_home: &Path) -> Result<()> {
    let Some(_serve_lock) = try_acquire_serve_lock(coven_home)? else {
        return Ok(());
    };
    clear_status(coven_home)?;
    let socket = daemon_socket_path(coven_home);
    if socket.exists() {
        std::fs::remove_file(&socket)
            .with_context(|| format!("failed to remove daemon socket {}", socket.display()))?;
    }
    Ok(())
}

pub(super) fn clear_status_and_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<()> {
    deadline.remaining("cleaning up Coven daemon lifecycle state")?;
    clear_status_and_socket(coven_home)?;
    deadline.remaining("cleaning up Coven daemon lifecycle state")?;
    Ok(())
}

#[cfg(all(test, unix))]
pub(super) fn daemon_status_from_default_socket(coven_home: &Path) -> Result<Option<DaemonStatus>> {
    daemon_status_from_default_socket_until(
        coven_home,
        LifecycleDeadline::after(DAEMON_LIFECYCLE_TIMEOUT)?,
    )
}

#[cfg(unix)]
pub(super) fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_health_home(
        coven_home,
        deadline.remaining("probing default Coven daemon socket")?,
    )
}

#[cfg(windows)]
pub(super) fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_pipe_until(&daemon_windows_pipe_name(coven_home)?, deadline)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn daemon_status_from_default_socket_until(
    coven_home: &Path,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    let _ = coven_home;
    let _ = deadline;
    Ok(None)
}

#[cfg(any(windows, test))]
pub(super) fn windows_status_matches_authenticated_health(
    recorded: &DaemonStatus,
    live: &DaemonStatus,
) -> bool {
    recorded.pid == live.pid
        && recorded.started_at == live.started_at
        && recorded.socket == live.socket
        && match recorded.process_creation_time {
            Some(recorded_creation_time) => {
                live.process_creation_time == Some(recorded_creation_time)
            }
            None => true,
        }
}

#[cfg(any(windows, test))]
pub(super) fn resolved_windows_daemon_status(
    recorded: &DaemonStatus,
    live: &DaemonStatus,
) -> Option<DaemonStatus> {
    windows_status_matches_authenticated_health(recorded, live).then(|| live.clone())
}

#[cfg(test)]
pub(super) fn daemon_status_from_windows_probe<P>(
    pipe_name: &str,
    probe: P,
) -> Result<Option<DaemonStatus>>
where
    P: FnOnce(
        &str,
        Duration,
    )
        -> std::result::Result<Option<(u16, Vec<u8>, u32, u64)>, coven_client::ClientError>,
{
    daemon_status_from_windows_probe_until(
        pipe_name,
        LifecycleDeadline::after(Duration::from_secs(2))?,
        probe,
    )
}

#[cfg(any(windows, test))]
pub(super) fn daemon_status_from_windows_probe_until<P>(
    pipe_name: &str,
    deadline: LifecycleDeadline,
    probe: P,
) -> Result<Option<DaemonStatus>>
where
    P: FnOnce(
        &str,
        Duration,
    )
        -> std::result::Result<Option<(u16, Vec<u8>, u32, u64)>, coven_client::ClientError>,
{
    let timeout = deadline.remaining("probing Windows daemon health")?;
    let Some((response_status, body, server_pid, server_creation_time)) =
        probe(pipe_name, timeout).map_err(anyhow::Error::new)?
    else {
        return Ok(None);
    };
    anyhow::ensure!(
        response_status == 200,
        "Windows daemon health returned HTTP {response_status}"
    );
    let body: DaemonHealthStatus =
        serde_json::from_slice(&body).context("failed to parse Windows health response")?;
    let Some(mut daemon) = body.daemon.filter(|_| body.ok) else {
        return Ok(None);
    };
    anyhow::ensure!(
        daemon.socket == pipe_name,
        "Windows daemon health reported a pipe for a different Coven home"
    );
    anyhow::ensure!(
        daemon.pid == server_pid,
        "Windows daemon health PID did not match the authenticated pipe server"
    );
    match daemon.process_creation_time {
        Some(reported) => anyhow::ensure!(
            reported.get() == server_creation_time,
            "Windows daemon health process creation time did not match the authenticated pipe server"
        ),
        None => {
            daemon.process_creation_time =
                Some(WindowsProcessCreationTime::new(server_creation_time)?);
        }
    }
    Ok(Some(daemon))
}

#[cfg(all(windows, test))]
pub(super) fn daemon_status_from_windows_pipe(pipe_name: &str) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_pipe_with_timeout(pipe_name, Duration::from_secs(2))
}

#[cfg(all(windows, test))]
pub(super) fn daemon_status_from_windows_pipe_with_timeout(
    pipe_name: &str,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_probe_until(
        pipe_name,
        LifecycleDeadline::after(timeout)?,
        |pipe_name, timeout| {
            coven_client::probe_windows_daemon_health_with_identity(pipe_name, timeout).map(
                |probe| {
                    probe.map(|probe| {
                        (
                            probe.status,
                            probe.body,
                            probe.server_pid,
                            probe.process_creation_time,
                        )
                    })
                },
            )
        },
    )
}

#[cfg(windows)]
pub(super) fn daemon_status_from_windows_pipe_until(
    pipe_name: &str,
    deadline: LifecycleDeadline,
) -> Result<Option<DaemonStatus>> {
    daemon_status_from_windows_probe_until(pipe_name, deadline, |pipe_name, _| {
        coven_client::probe_windows_daemon_health_with_identity_until(pipe_name, deadline.instant)
            .map(|probe| {
                probe.map(|probe| {
                    (
                        probe.status,
                        probe.body,
                        probe.server_pid,
                        probe.process_creation_time,
                    )
                })
            })
    })
}

/// Read one HTTP response without relying on the peer closing the transport.
///
/// Local sockets and especially Windows named pipes may remain open after a
/// response. HTTP/1.1 frames the body with Content-Length, so consume exactly
/// that many bytes. The reader is expected to be nonblocking; WouldBlock is
/// retried until `timeout` expires.
#[cfg(test)]
pub(crate) fn read_http_response_with_deadline<R: Read>(
    reader: &mut R,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<(u16, Vec<u8>)> {
    const MAX_RESPONSE_HEADERS: usize = 64 * 1024;

    let deadline = Instant::now() + timeout;
    let mut received = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 4096];
    let mut framing: Option<(u16, usize, usize)> = None;

    loop {
        if let Some((status, body_start, content_length)) = framing {
            if received.len() >= body_start + content_length {
                return Ok((
                    status,
                    received[body_start..body_start + content_length].to_vec(),
                ));
            }
        }
        if Instant::now() >= deadline {
            anyhow::bail!("timed out reading Coven daemon HTTP response");
        }

        match reader.read(&mut chunk) {
            Ok(0) => anyhow::bail!(
                "Coven daemon closed the connection before its HTTP response completed"
            ),
            Ok(n) => {
                received.extend_from_slice(&chunk[..n]);
                if framing.is_none() {
                    if received.len() > MAX_RESPONSE_HEADERS {
                        anyhow::bail!("Coven daemon HTTP response headers exceeded {MAX_RESPONSE_HEADERS} bytes");
                    }
                    if let Some(header_end) = find_http_header_end(&received) {
                        let status = response_status(&received[..header_end])?;
                        let content_length = response_content_length(&received[..header_end])?;
                        if content_length > max_body_bytes {
                            anyhow::bail!(
                                "Coven daemon HTTP response body exceeded {max_body_bytes} bytes"
                            );
                        }
                        framing = Some((status, header_end + 4, content_length));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error).context("failed to read Windows health response"),
        }
    }
}

#[cfg(test)]
pub(super) fn response_status(headers: &[u8]) -> Result<u16> {
    let headers =
        std::str::from_utf8(headers).context("daemon HTTP response headers were not UTF-8")?;
    headers
        .split("\r\n")
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("daemon HTTP response omitted its status")?
        .parse::<u16>()
        .context("daemon HTTP response had an invalid status")
}

#[cfg(test)]
pub(super) fn find_http_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

#[cfg(test)]
pub(super) fn response_content_length(headers: &[u8]) -> Result<usize> {
    let headers =
        std::str::from_utf8(headers).context("daemon HTTP response headers were not UTF-8")?;
    headers
        .split("\r\n")
        .skip(1)
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim())
        })
        .context("daemon HTTP response omitted Content-Length")?
        .parse::<usize>()
        .context("daemon HTTP response had an invalid Content-Length")
}

#[cfg(unix)]
pub(super) fn unix_daemon_health_matches_status(
    coven_home: &Path,
    expected: &DaemonStatus,
    timeout: Duration,
) -> Result<bool> {
    unix_authenticated_daemon_status(coven_home, expected, timeout).map(|status| status.is_some())
}

#[cfg(unix)]
pub(super) fn unix_authenticated_daemon_status(
    coven_home: &Path,
    expected: &DaemonStatus,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    if !unix_status_matches_selected_home(coven_home, expected) {
        return Ok(None);
    }
    Ok(coven_client::probe_unix_daemon_health(coven_home, timeout)
        .map_err(anyhow::Error::new)?
        .filter(|status| status.pid == expected.pid && status.started_at == expected.started_at)
        .map(|status| DaemonStatus {
            pid: status.pid,
            started_at: status.started_at,
            socket: status.socket,
            process_creation_time: None,
        }))
}

#[cfg(unix)]
pub(super) fn daemon_status_from_health_home(
    coven_home: &Path,
    timeout: Duration,
) -> Result<Option<DaemonStatus>> {
    Ok(coven_client::probe_unix_daemon_health(coven_home, timeout)
        .map_err(anyhow::Error::new)?
        .map(|status| DaemonStatus {
            pid: status.pid,
            started_at: status.started_at,
            socket: status.socket,
            process_creation_time: None,
        }))
}

pub(super) fn canonical_lifecycle_home(coven_home: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        coven_client::validate_unix_daemon_path_encoding(coven_home).map_err(anyhow::Error::new)?;
        ensure_private_coven_home(coven_home)?;
        coven_client::canonical_unix_daemon_home(coven_home).map_err(anyhow::Error::new)
    }
    #[cfg(not(unix))]
    {
        ensure_windows_supervised_or_private_coven_home(coven_home)?;
        Ok(coven_home.to_path_buf())
    }
}

#[cfg(unix)]
pub(super) fn unix_status_matches_selected_home(coven_home: &Path, status: &DaemonStatus) -> bool {
    use std::os::unix::fs::MetadataExt;

    let selected = daemon_socket_path(coven_home);
    let recorded = Path::new(&status.socket);
    if recorded.is_absolute() && recorded == selected {
        return true;
    }
    let same_socket = |candidate: &Path| {
        let (Ok(selected_canonical), Ok(recorded_canonical)) = (
            std::fs::canonicalize(&selected),
            std::fs::canonicalize(candidate),
        ) else {
            return false;
        };
        if recorded_canonical != selected_canonical {
            return false;
        }
        let (Ok(selected), Ok(recorded)) = (
            std::fs::metadata(selected_canonical),
            std::fs::metadata(recorded_canonical),
        ) else {
            return false;
        };
        selected.dev() == recorded.dev() && selected.ino() == recorded.ino()
    };
    if recorded.is_absolute() {
        return same_socket(recorded);
    }
    same_socket(recorded)
        || selected
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .any(|base| same_socket(&base.join(recorded)))
}
