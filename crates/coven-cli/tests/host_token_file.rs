//! A Castle token file must be readable by its owner alone.
//!
//! Mode `0600` does not say that on macOS: an access-control entry can still
//! grant the file to another user or group. The pinned coven-host refuses such
//! a file, and these tests hold the pin to that through the installed command.
#![cfg(target_os = "macos")]

#[path = "support/serialized_spawn.rs"]
mod serialized_spawn;
use serialized_spawn::SerializedSpawn;

use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);

/// Kills the peer if a test fails before stopping it.
struct Peer(Child);

impl Drop for Peer {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn token_file(directory: &Path) -> anyhow::Result<std::path::PathBuf> {
    let file = directory.join("access");
    fs::write(&file, "5c".repeat(32))?;
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

fn chmod(argument: &[&str], file: &Path) -> anyhow::Result<()> {
    let status = Command::new("/bin/chmod")
        .args(argument)
        .arg(file)
        .status_serialized()?;
    anyhow::ensure!(status.success(), "chmod {argument:?} exited {status}");
    Ok(())
}

fn serve(base: &Path, access: &Path) -> anyhow::Result<Peer> {
    Ok(Peer(
        Command::new(env!("CARGO_BIN_EXE_coven"))
            .args(["host", "serve", "--port", "0", "--storage"])
            .arg(base.join("peer"))
            .arg("--token-file")
            .arg(access)
            .env("COVEN_HOME", base.join("home"))
            .env_remove("COVEN_HOST_STATE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_serialized()?,
    ))
}

#[test]
fn token_file_granted_to_another_principal_by_acl_is_refused() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let base = temporary.path().canonicalize()?;
    let access = token_file(&base)?;
    chmod(&["+a", "everyone allow read"], &access)?;
    assert_eq!(
        fs::metadata(&access)?.permissions().mode() & 0o777,
        0o600,
        "the mode still looks private; only the ACL exposes the file"
    );

    let mut peer = serve(&base, &access)?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = peer.0.try_wait()? {
            break status;
        }
        assert!(
            started.elapsed() < LIMIT,
            "the peer kept serving with a token file another principal can read"
        );
        thread::sleep(Duration::from_millis(50));
    };
    let mut refusal = String::new();
    peer.0
        .stderr
        .take()
        .expect("piped stderr")
        .read_to_string(&mut refusal)?;
    assert!(!status.success(), "{refusal}");
    assert!(
        refusal.contains("owner-only token file") && refusal.contains("ACL"),
        "the refusal must name the cause: {refusal}"
    );
    assert!(
        !base.join("peer").join("host.sqlite").exists(),
        "a refused token file must not create peer storage"
    );
    Ok(())
}

#[test]
fn token_file_serves_again_once_the_acl_is_removed() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let base = temporary.path().canonicalize()?;
    let access = token_file(&base)?;
    chmod(&["+a", "everyone allow read"], &access)?;
    chmod(&["-N"], &access)?;

    let mut peer = serve(&base, &access)?;
    let stdout = peer.0.stdout.take().expect("piped stdout");
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = sender.send(line);
    });
    let line = receiver.recv_timeout(LIMIT).unwrap_or_default();
    assert!(
        line.starts_with("Serving Castle demo on "),
        "the same file without its ACL must be accepted; first line: {line:?}"
    );
    Ok(())
}
