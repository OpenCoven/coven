//! Execute the reviewed source directly in a contained process. No harness
//! receives shell permission, and the script path is never reopened by sh.
use super::*;
use std::io::Read;
use std::os::{fd::OwnedFd, unix::net::UnixStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_CONTEXT: usize = 64 * 1024;

pub(super) fn gather(
    inv: &Invocation,
    source: &str,
    cancelled: &dyn Fn() -> bool,
    coven: &Path,
) -> Result<String> {
    let tools = tempfile::tempdir()?;
    std::os::unix::fs::symlink(coven, tools.path().join("coven"))?;
    let path = std::env::join_paths([
        tools.path(),
        Path::new("/usr/bin"),
        Path::new("/bin"),
        Path::new("/opt/homebrew/bin"),
        Path::new("/usr/local/bin"),
    ])?;
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let mut command = Command::new("/bin/sh");
    command
        .env_clear()
        .env("PATH", path)
        .current_dir(&inv.args[1])
        .arg("-c")
        .arg(source)
        .arg(&inv.script)
        .args(&inv.args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::from(OwnedFd::from(writer)));
    for key in [
        "HOME",
        "COVEN_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "TZ",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    ensure!(!cancelled(), "journal cancelled");
    let (mut child, mut tree) = crate::pty_runner::spawn_strict_child_process_tree(&mut command)?;
    drop(command);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut output = Vec::new();
    let result = (|| -> Result<()> {
        let mut buf = [0; 4096];
        loop {
            ensure!(
                !cancelled() && Instant::now() < deadline,
                "journal stopped or timed out"
            );
            match reader.read(&mut buf) {
                Ok(0) if crate::pty_runner::poll_child_exit_without_reaping(&child)? => break,
                Ok(0) => {}
                Ok(n) => {
                    ensure!(
                        output.len() + n <= MAX_CONTEXT,
                        "journal output exceeds limit"
                    );
                    output.extend_from_slice(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    })();
    if result.is_err() {
        tree.terminate(&mut child);
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success(), "journal context command failed");
    let facts = String::from_utf8(output)?;
    ensure!(
        facts.starts_with("== DATES\n")
            && facts.contains("\n== FILES\n")
            && !facts.lines().any(|l| l.starts_with("failed:")),
        "invalid journal context"
    );
    Ok(facts)
}
