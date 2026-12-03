//! Fixed local consumer commands. The owner installs the runtime and provisions its identity separately from every request.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Installation {
    executable: PathBuf,
    executable_sha256: String,
}

use super::HostOperation;
pub(super) fn exchange(home: &Path, packet: &Value, operation: HostOperation) -> Result<Value> {
    let root = home.join("psyche-bridge");
    let config = root.join("config.toml");
    let manifest = root.join("integration.json");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let uid = fs::metadata(home)?.uid();
        for path in [&root, &manifest, &config] {
            let metadata = fs::symlink_metadata(path)?;
            ensure!(
                metadata.uid() == uid && metadata.mode() & 0o077 == 0 && !metadata.is_symlink(),
                "owner-private bridge configuration required"
            );
        }
    }
    let mut contents = Vec::new();
    File::open(manifest)?
        .take(4097)
        .read_to_end(&mut contents)?;
    ensure!(contents.len() <= 4096, "bridge configuration too large");
    let installation: Installation = serde_json::from_slice(&contents)?;
    ensure!(
        installation.executable.is_absolute(),
        "absolute installed Psyche path required"
    );
    let launch = tempfile::tempdir_in(&root)?;
    let executable = launch.path().join("psyche");
    let mut snapshot = File::create_new(&executable)?;
    let mut hash = Sha256::new();
    let mut file = File::open(&installation.executable)?;
    ensure!(
        file.metadata()?.is_file(),
        "Psyche executable is not a regular file"
    );
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        snapshot.write_all(&buf[..n])?;
    }
    let hex = hash
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    ensure!(
        hex == installation.executable_sha256,
        "installed Psyche digest differs from pin"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        snapshot.set_permissions(fs::Permissions::from_mode(0o500))?;
    }
    drop(snapshot);
    let mut input = tempfile::NamedTempFile::new_in(launch.path())?;
    serde_json::to_writer(&mut input, packet)?;
    input.flush()?;
    let mut command = Command::new(executable);
    command
        .env_clear()
        .arg("--config")
        .arg(config)
        .arg("automation");
    match operation {
        HostOperation::Negotiate => {
            command.arg("host-count");
        }
        mode => {
            command
                .arg(if mode == HostOperation::Adopt {
                    "adopt"
                } else {
                    "lookup"
                })
                .arg("--packet")
                .arg(input.path());
        }
    }
    let mut child = command
        .current_dir(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let output = child.stdout.take().context("missing consumer output")?;
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = output.take(16385).read_to_end(&mut bytes).map(|_| bytes);
        let _ = send.send(result);
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!("consumer deadline");
        }
        thread::sleep(Duration::from_millis(10));
    };
    ensure!(status.success(), "consumer has no confirmed result");
    let bytes = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()))??;
    ensure!(bytes.len() <= 16384, "consumer output is too large");
    let response: Value = serde_json::from_slice(&bytes)?;
    if operation == HostOperation::Negotiate {
        ensure!(
            response["status"] == "observed"
                && response["profile"] == super::PROFILE
                && response["audience"] == "psyche.automation.v1"
                && response["count"].as_u64().is_some(),
            "unsupported consumer profile"
        );
        return Ok(response);
    }
    ensure!(
        matches!(
            response["status"].as_str(),
            Some("result_available" | "verified")
        ) && response["executionId"].is_string()
            && response["executionId"] == response["result"]["executionId"],
        "unknown consumer response"
    );
    Ok(response["result"].clone())
}
