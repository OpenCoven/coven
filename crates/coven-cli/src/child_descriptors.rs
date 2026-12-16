//! Shared by the daemon and the standalone setup integration harness.
#[cfg(unix)]
use std::io;

/// Keeps descriptors that another thread has created but not yet marked
/// close-on-exec out of a plain child (#1844). Unlike
/// `configure_child_process_tree_command` it leaves the child in the
/// caller's session and process group.
#[cfg(unix)]
pub(crate) fn seal_inherited_descriptors(command: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    // Prepared before fork: allocation is not async-signal-safe.
    let mut inherited = InheritedDescriptorSweep::prepare();
    // SAFETY: the hook runs in the forked child before exec and only marks
    // descriptors close-on-exec, without allocating or taking locks.
    unsafe {
        command.pre_exec(move || inherited.mark_close_on_exec());
    }
}

#[cfg(not(unix))]
pub(crate) fn seal_inherited_descriptors(_command: &mut std::process::Command) {}

/// Marks every descriptor from 3 up close-on-exec in a child about to exec.
///
/// A child forked from a multithreaded process inherits every descriptor that
/// exists at that instant. On macOS, std creates pipes, sockets and accepted
/// connections first and marks them close-on-exec only afterwards, because
/// there is no `pipe2` or `accept4`. A fork landing in that gap gave a harness
/// tree another session's pipe write end, so that session's output never
/// reached EOF and its quiescence wait failed (#1067). A harness tree inherits
/// nothing past stdio. The protocol descriptors used before exec are already
/// close-on-exec, so marking the rest leaves them working until exec.
///
/// The sweep is exhaustive or it fails. A numeric probe is not: a descriptor
/// opened before the soft `RLIMIT_NOFILE` was lowered sits above any bound
/// `sysconf` reports. Linux therefore uses `close_range`, or lists
/// `/proc/self/fd` where that is unavailable, and macOS lists the process's
/// descriptors. Elsewhere no complete listing is known and the spawn fails.
#[cfg(unix)]
pub(crate) struct InheritedDescriptorSweep {
    // On macOS the child lists its open descriptors into this buffer.
    #[cfg(target_os = "macos")]
    listed: Vec<libc::proc_fdinfo>,
    #[cfg(test)]
    fault: SweepFault,
}

/// Faults a test injects into the sweeps its thread prepares.
#[cfg(all(unix, test))]
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SweepFault {
    /// Take the `/proc/self/fd` path as if `close_range` were unavailable.
    #[cfg(target_os = "linux")]
    pub(crate) close_range_unavailable: bool,
    /// Fail marking this descriptor with EPERM.
    pub(crate) mark_fails: Option<libc::c_int>,
}

#[cfg(all(unix, test))]
thread_local! {
    pub(crate) static SWEEP_FAULT: std::cell::Cell<SweepFault> = std::cell::Cell::new(SweepFault::default());
}

#[cfg(unix)]
impl InheritedDescriptorSweep {
    pub(crate) fn prepare() -> Self {
        #[cfg(target_os = "macos")]
        let listed = {
            let needed = unsafe {
                libc::proc_pidinfo(
                    libc::getpid(),
                    libc::PROC_PIDLISTFDS,
                    0,
                    std::ptr::null_mut(),
                    0,
                )
            };
            let open =
                usize::try_from(needed).unwrap_or(0) / std::mem::size_of::<libc::proc_fdinfo>();
            // Room for descriptors opened before fork. A listing that fills
            // the buffer may be truncated, and the spawn then fails.
            Vec::with_capacity(open * 2 + 1024)
        };
        Self {
            #[cfg(target_os = "macos")]
            listed,
            #[cfg(test)]
            fault: SWEEP_FAULT.with(std::cell::Cell::get),
        }
    }

    /// Runs in the forked child and is async-signal-safe: an error carries
    /// the raw errno and allocates nothing.
    pub(crate) unsafe fn mark_close_on_exec(&mut self) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            // std already creates descriptors close-on-exec atomically on
            // Linux (`pipe2`, `accept4`, `SOCK_CLOEXEC`); this marks what the
            // daemon inherited or a library opened without the flag.
            #[cfg(test)]
            let close_range_available = !self.fault.close_range_unavailable;
            #[cfg(not(test))]
            let close_range_available = true;
            if close_range_available
                && unsafe {
                    libc::syscall(
                        libc::SYS_close_range,
                        3_u32,
                        u32::MAX,
                        libc::CLOSE_RANGE_CLOEXEC,
                    )
                } == 0
            {
                return Ok(());
            }
            // Before 5.11, or where seccomp filters `close_range`.
            unsafe { self.mark_proc_listed() }
        }
        #[cfg(target_os = "macos")]
        {
            unsafe { self.mark_listed() }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            Err(io::Error::from_raw_os_error(libc::ENOTSUP))
        }
    }

    /// Loads the descriptors from `proc_pidinfo`, failing when the listing
    /// failed or may have been truncated.
    #[cfg(target_os = "macos")]
    unsafe fn load_listed(&mut self) -> io::Result<usize> {
        let entry = std::mem::size_of::<libc::proc_fdinfo>();
        let capacity = (self.listed.capacity() * entry).min(libc::c_int::MAX as usize);
        let written = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDLISTFDS,
                0,
                self.listed.as_mut_ptr().cast(),
                capacity as libc::c_int,
            )
        };
        if written <= 0 {
            return Err(io::Error::last_os_error());
        }
        if written as usize >= capacity {
            return Err(io::Error::from_raw_os_error(libc::EOVERFLOW));
        }
        if !(written as usize).is_multiple_of(entry) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        Ok(written as usize / entry)
    }

    /// The guardian never execs, so marking descriptors close-on-exec does
    /// not suffice. List after remapping, in the single-threaded child. A
    /// partial listing or failed close must abort before containment is acked.
    ///
    /// # Safety
    /// Only call after fork in the guardian, with its protocol descriptors
    /// already remapped below `first`. The buffer must be prepared before fork.
    #[cfg(target_os = "macos")]
    pub(crate) unsafe fn close_from(&mut self, first: libc::c_int) -> io::Result<()> {
        let count = unsafe { self.load_listed() }?;
        for index in 0..count {
            // SAFETY: load_listed verified complete entries within capacity.
            let fd = unsafe { (*self.listed.as_ptr().add(index)).proc_fd };
            if fd >= first && unsafe { libc::close(fd) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    unsafe fn mark_listed(&mut self) -> io::Result<()> {
        let count = unsafe { self.load_listed() }?;
        for index in 0..count {
            let fd = unsafe { (*self.listed.as_ptr().add(index)).proc_fd };
            if fd >= 3 {
                unsafe { self.mark(fd) }?;
            }
        }
        Ok(())
    }

    /// Marks each descriptor `/proc/self/fd` lists. It is read with raw
    /// `getdents64` into a stack buffer, because `opendir` allocates.
    #[cfg(target_os = "linux")]
    unsafe fn mark_proc_listed(&self) -> io::Result<()> {
        let directory = loop {
            let fd = unsafe {
                libc::open(
                    c"/proc/self/fd".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            };
            if fd >= 0 {
                break fd;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        };
        let marked = unsafe { self.mark_directory_entries(directory) };
        unsafe { libc::close(directory) };
        marked
    }

    #[cfg(target_os = "linux")]
    unsafe fn mark_directory_entries(&self, directory: libc::c_int) -> io::Result<()> {
        // linux_dirent64: d_ino (8), d_off (8), d_reclen (2), d_type (1), then
        // the NUL-terminated name.
        const NAME_OFFSET: usize = 19;
        #[repr(C, align(8))]
        struct Entries([u8; 4096]);
        let mut entries = Entries([0; 4096]);
        loop {
            let read = unsafe {
                libc::syscall(
                    libc::SYS_getdents64,
                    directory,
                    entries.0.as_mut_ptr(),
                    entries.0.len(),
                )
            };
            if read == 0 {
                return Ok(());
            }
            if read < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return Err(error);
            }
            let filled = &entries.0[..read as usize];
            let mut offset = 0;
            while offset < filled.len() {
                let record = &filled[offset..];
                let length = match record.get(16..18) {
                    Some(&[low, high]) => usize::from(u16::from_ne_bytes([low, high])),
                    _ => 0,
                };
                let Some(name) = record.get(NAME_OFFSET..length) else {
                    return Err(io::Error::from_raw_os_error(libc::EIO));
                };
                if let Some(fd) = listed_descriptor(name) {
                    if fd >= 3 && fd != directory {
                        unsafe { self.mark(fd) }?;
                    }
                }
                offset += length;
            }
        }
    }

    /// Marks `fd` close-on-exec. EBADF means it is not open, so nothing can
    /// be inherited through it; any other failure is returned.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    unsafe fn mark(&self, fd: libc::c_int) -> io::Result<()> {
        #[cfg(test)]
        if self.fault.mark_fails == Some(fd) {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let flags = loop {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags >= 0 {
                break flags;
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EBADF) => return Ok(()),
                _ => return Err(error),
            }
        };
        if flags & libc::FD_CLOEXEC != 0 {
            return Ok(());
        }
        loop {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                return Err(error);
            }
        }
    }
}

/// The descriptor a `/proc/self/fd` entry names, or None for `.` and `..`.
#[cfg(target_os = "linux")]
pub(crate) fn listed_descriptor(name: &[u8]) -> Option<libc::c_int> {
    let mut fd: libc::c_int = 0;
    let mut digits = 0;
    for &byte in name.iter().take_while(|byte| **byte != 0) {
        if !byte.is_ascii_digit() {
            return None;
        }
        fd = fd
            .checked_mul(10)?
            .checked_add(libc::c_int::from(byte - b'0'))?;
        digits += 1;
    }
    (digits > 0).then_some(fd)
}
