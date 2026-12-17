//! Fixed local consumer commands. The owner installs the runtime and provisions its identity separately from every request.
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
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
pub(super) struct Installed {
    launch: tempfile::TempDir,
}
impl Installed {
    pub(super) fn prepare(home: &Path) -> Result<Self> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let root = home.join("psyche-bridge");
        let uid = check_dir(home, &root)?;
        let mut manifest = open_regular(&root.join("integration.json"), Some(uid))?;
        let mut bytes = Vec::new();
        copy_bounded(&mut manifest, &mut bytes, 4096, deadline)?;
        let installation: Installation = serde_json::from_slice(&bytes)?;
        ensure!(
            installation.executable.is_absolute(),
            "absolute installed Psyche path required"
        );
        let launch = tempfile::tempdir_in(&root)?;
        let mut config = open_regular(&root.join("config.toml"), Some(uid))?;
        copy_bounded(
            &mut config,
            &mut File::create_new(launch.path().join("config.toml"))?,
            65536,
            deadline,
        )?;
        let mut executable = open_regular(&installation.executable, None)?;
        let mut snapshot = File::create_new(launch.path().join("psyche"))?;
        let digest = copy_bounded(&mut executable, &mut snapshot, 512 * 1024 * 1024, deadline)?;
        ensure!(
            digest == installation.executable_sha256,
            "installed Psyche digest differs from pin"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            snapshot.set_permissions(fs::Permissions::from_mode(0o500))?;
        }
        drop(snapshot);
        Ok(Self { launch })
    }
    pub(super) fn exchange(
        &self,
        home: &Path,
        packet: &Value,
        operation: HostOperation<'_>,
    ) -> Result<Value> {
        let launch = &self.launch;
        let root = launch.path();
        let executable = root.join("psyche");
        let config = root.join("config.toml");
        let mut input = tempfile::NamedTempFile::new_in(launch.path())?;
        serde_json::to_writer(&mut input, packet)?;
        input.flush()?;
        let mut command = crate::pty_runner::sealed_command(executable);
        command.env_clear().arg("--config").arg(config);
        if matches!(operation, HostOperation::FiniteRead) {
            ensure!(
                input.as_file().metadata()?.len() <= 16384,
                "finite input too large"
            );
            command.arg("finite-inspect").stdin(input.reopen()?);
        } else {
            command.arg("automation");
        }
        let mut event_query;
        match operation {
            HostOperation::FiniteRead => {}
            HostOperation::ProtectedStep
            | HostOperation::ProtectedLookup
            | HostOperation::ProtectedClose
            | HostOperation::ProtectedReserve => {
                command
                    .arg(match operation {
                        HostOperation::ProtectedStep => "protected-step",
                        HostOperation::ProtectedClose => "protected-close",
                        HostOperation::ProtectedReserve => "protected-reserve-approval",
                        _ => "protected-lookup",
                    })
                    .arg("--packet")
                    .arg(input.path());
            }
            HostOperation::Events(query) => {
                event_query = tempfile::NamedTempFile::new_in(root)?;
                let bytes = serde_json::to_vec(query)?;
                ensure!(bytes.len() <= 4096, "event query too large");
                event_query.write_all(&bytes)?;
                event_query.flush()?;
                command
                    .arg("events")
                    .arg("--packet")
                    .arg(input.path())
                    .arg("--query")
                    .arg(event_query.path());
            }
            HostOperation::NegotiateProtected => {
                command.arg("protected-count");
            }
            HostOperation::Negotiate => {
                command.arg("host-count");
            }
            HostOperation::NegotiatePair(profile) => {
                command.arg("pair-host-count");
                // The original pair is advertised without a selector, so an earlier
                // host still negotiates it. Any other pair profile is named exactly.
                if profile != super::PAIR_PROFILE {
                    command.arg("--profile").arg(profile);
                }
            }
            HostOperation::Adopt(..) => {
                command
                    .arg("adopt")
                    .arg("--packet")
                    .arg(input.path())
                    .arg("--live");
            }
            HostOperation::Lookup | HostOperation::Inspect => {
                command.arg("lookup").arg("--packet").arg(input.path());
            }
        }
        command.current_dir(home.join("psyche-bridge"));
        converse(command, home, packet, operation)
    }
}

/// Runs one consumer process to its end over its stdin and stdout.
pub(super) fn converse(
    mut command: std::process::Command,
    home: &Path,
    packet: &Value,
    operation: HostOperation<'_>,
) -> Result<Value> {
    if !matches!(operation, HostOperation::FiniteRead) {
        command.stdin(Stdio::piped());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let result = frames(&mut child, home, packet, operation);
    // Reap on every exit, including malformed frames, timeouts and a revoked
    // grant. Stderr is discarded and structured refusal never returns stdout.
    if result.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

#[cfg(unix)]
fn check_dir(home: &Path, root: &Path) -> Result<u32> {
    use std::os::unix::fs::MetadataExt;
    let uid = fs::metadata(home)?.uid();
    let metadata = fs::symlink_metadata(root)?;
    ensure!(
        metadata.is_dir() && metadata.uid() == uid && metadata.mode() & 0o077 == 0,
        "owner-private bridge directory required"
    );
    Ok(uid)
}
#[cfg(not(unix))]
fn check_dir(_home: &Path, _root: &Path) -> Result<u32> {
    anyhow::bail!("unsupported local bridge platform")
}

fn open_regular(path: &Path, owner: Option<u32>) -> Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "regular file required");
    #[cfg(unix)]
    if let Some(uid) = owner {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.uid() == uid && metadata.mode() & 0o077 == 0,
            "owner-private bridge configuration required"
        );
    }
    #[cfg(not(unix))]
    let _ = owner;
    Ok(file)
}
fn copy_bounded(
    file: &mut File,
    dest: &mut impl Write,
    limit: u64,
    deadline: Instant,
) -> Result<String> {
    ensure!(
        file.metadata()?.len() <= limit,
        "installation exceeds limit"
    );
    let mut remaining = limit;
    let mut hash = Sha256::new();
    let mut buf = [0_u8; 65536];
    loop {
        ensure!(Instant::now() < deadline, "installation deadline");
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remaining = remaining
            .checked_sub(n as u64)
            .context("installation exceeds limit")?;
        hash.update(&buf[..n]);
        dest.write_all(&buf[..n])?;
    }
    Ok(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn frames(
    child: &mut Child,
    home: &Path,
    packet: &Value,
    operation: HostOperation<'_>,
) -> Result<Value> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let stdout = child.stdout.take().context("missing consumer stdout")?;
    let (send, recv) = mpsc::sync_channel(2);
    let event_page = matches!(operation, HostOperation::Events(_));
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout.take(32769));
        // A challenge, one request per lane and the report, then the end of output.
        for _ in 0..5 {
            let mut bytes = Vec::new();
            let frame = reader.read_until(b'\n', &mut bytes);
            if frame.is_err() || bytes.is_empty() {
                break;
            }
            if bytes.len() > 16384 || bytes.last() != Some(&b'\n') {
                let _ = send.send(Err("unbounded frame"));
                break;
            }
            let frame = if event_page {
                super::events::decode_frame(&bytes[..bytes.len() - 1])
            } else {
                serde_json::from_slice::<Value>(&bytes).map_err(|_| "invalid frame")
            };
            if send.send(frame).is_err() {
                break;
            }
        }
    });
    let next = || -> Result<Value> {
        recv.recv_timeout(deadline.saturating_duration_since(Instant::now()))?
            .map_err(anyhow::Error::msg)
    };
    let response = next()?;
    if response["status"] == "admission_challenge" {
        let HostOperation::Adopt(conn, delivery) = operation else {
            anyhow::bail!("unexpected challenge")
        };
        let nonce = response["nonce"].as_str().context("missing nonce")?;
        ensure!(
            response.as_object().is_some_and(|o| o.len() == 2),
            "unknown challenge fields"
        );
        let permit = super::recovery::commit_issuance(conn, home, packet, nonce)?;
        if delivery.lanes.is_some() {
            let admitted = admit_lanes(
                child, conn, home, packet, &permit, delivery, &recv, deadline,
            );
            // Reap a child that was refused or went quiet before reporting anything.
            if admitted.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            let (input, report) = admitted?;
            // The child's stdin stays open until its report, so a stop can reach the last lane.
            drop(input);
            return finish(child, report, &recv, deadline, operation);
        }
        return super::recovery::deliver_issued(conn, home, packet, &permit, delivery, || {
            let completed = (|| {
                write_live_permit(child, &permit)?;
                finish(child, next()?, &recv, deadline, operation)
            })();
            // Reap an uncertain child while the writer still serializes withdrawal.
            if completed.is_err() {
                let _ = child.kill();
                let _ = child.wait();
            }
            completed
        });
    }
    finish(child, response, &recv, deadline, operation)
}

/// A host that asks per worker gets the host permit, then one decision for each lane in
/// order. The writer gate covers each pipe write and nothing longer, so an owner stop can
/// commit while a worker runs and withholds the next lane. While an admitted worker runs,
/// a committed stop of this exact attempt is written to the child once (#2015). Returns the
/// still open stdin and the host's report.
#[allow(clippy::too_many_arguments)]
fn admit_lanes(
    child: &mut Child,
    conn: &rusqlite::Connection,
    home: &Path,
    packet: &Value,
    permit: &Value,
    delivery: &super::Delivery,
    recv: &Frames,
    deadline: Instant,
) -> Result<(std::process::ChildStdin, Value)> {
    let lanes = delivery
        .lanes
        .as_ref()
        .context("worker admission was not negotiated")?;
    let mut input = live_input(child)?;
    super::recovery::deliver_issued(conn, home, packet, permit, delivery, || {
        write_frame(&mut input, permit)
    })?;
    for _ in super::worker::Role::ORDER {
        // A host that advertised the capability and reports without asking is refused.
        let frame = await_frame(recv, deadline, || {
            super::worker::stop_running(conn, home, packet, lanes, |stop| {
                write_frame(&mut input, stop)
            })
        })?;
        // After a stop, the host may answer it in place of the next request. A request
        // that still arrives is decided as usual, and the committed stop refuses it.
        if lanes.stopped().is_some() && frame["status"] != "worker_admission_challenge" {
            return Ok((input, frame));
        }
        super::worker::admit(conn, home, packet, lanes, &frame, |admission| {
            write_frame(&mut input, admission)
        })?;
    }
    let report = await_frame(recv, deadline, || {
        super::worker::stop_running(conn, home, packet, lanes, |stop| {
            write_frame(&mut input, stop)
        })
    })?;
    Ok((input, report))
}

type Frames = mpsc::Receiver<std::result::Result<Value, &'static str>>;

/// How often a running worker's owner stop is looked for while the host is quiet.
const STOP_POLL: Duration = Duration::from_millis(25);

/// The host's next frame. Each quiet interval first offers `stop` the chance to write the
/// running worker's stop.
fn await_frame(
    recv: &Frames,
    deadline: Instant,
    mut stop: impl FnMut() -> Result<bool>,
) -> Result<Value> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match recv.recv_timeout(remaining.min(STOP_POLL)) {
            Ok(frame) => return frame.map_err(anyhow::Error::msg),
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline => {
                stop()?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(unix)]
fn live_input(child: &mut Child) -> Result<std::process::ChildStdin> {
    use rustix::fs::{fcntl_getfl, fcntl_setfl, OFlags};
    let input = child.stdin.take().context("missing consumer stdin")?;
    fcntl_setfl(&input, fcntl_getfl(&input)? | OFlags::NONBLOCK)?;
    Ok(input)
}

#[cfg(not(unix))]
fn live_input(_child: &mut Child) -> Result<std::process::ChildStdin> {
    Err(super::unsupported_host_platform())
}

fn write_frame(input: &mut std::process::ChildStdin, permit: &Value) -> Result<()> {
    let mut frame = serde_json::to_vec(permit)?;
    frame.push(b'\n');
    ensure!(frame.len() <= 4096, "admission frame too large");
    // No asynchronously scheduled writer can survive the authority transaction.
    input.write_all(&frame)?;
    Ok(())
}

fn write_live_permit(child: &mut Child, permit: &Value) -> Result<()> {
    write_frame(&mut live_input(child)?, permit)
}

#[derive(Debug)]
pub(super) enum LookupFailure {
    NotFound,
    Indeterminate,
    /// The host terminated a worker on a verified producer stop. The value is the exact
    /// report, which names the worker. It is never a result.
    Terminated(Value),
}
impl std::fmt::Display for LookupFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotFound => "not_found",
            Self::Indeterminate => "indeterminate",
            Self::Terminated(_) => "worker_terminated",
        })
    }
}
impl std::error::Error for LookupFailure {}

/// Exactly the host's report of a worker it terminated on a verified stop.
fn terminated(response: &Value) -> bool {
    let digest = |v: &Value| {
        v.as_str()
            .and_then(|v| v.strip_prefix("sha256:"))
            .is_some_and(|v| {
                v.len() == 64
                    && v.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
    };
    response.as_object().is_some_and(|o| o.len() == 4)
        && response["status"] == "worker_terminated"
        && response["executionId"]
            .as_str()
            .is_some_and(|e| e.starts_with("psyche-execution:") && e.len() <= 128)
        && response["role"]
            .as_str()
            .is_some_and(|r| !r.is_empty() && r.len() <= 64)
        && digest(&response["assignmentDigest"])
}

fn finish(
    child: &mut Child,
    response: Value,
    recv: &Frames,
    deadline: Instant,
    operation: HostOperation<'_>,
) -> Result<Value> {
    drop(child.stdin.take());
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        ensure!(Instant::now() < deadline, "consumer deadline");
        thread::sleep(Duration::from_millis(10));
    };
    ensure!(
        matches!(
            recv.recv_timeout(deadline.saturating_duration_since(Instant::now())),
            Err(mpsc::RecvTimeoutError::Disconnected)
        ),
        "extra consumer output"
    );
    if matches!(operation, HostOperation::FiniteRead) {
        ensure!(
            status.success() && response["status"] == "historical",
            "historical agreement unavailable"
        );
        return Ok(response);
    }
    if matches!(
        operation,
        HostOperation::ProtectedStep
            | HostOperation::ProtectedLookup
            | HostOperation::ProtectedClose
            | HostOperation::ProtectedReserve
    ) {
        ensure!(status.success(), "protected operation refused");
        return Ok(response);
    }
    if matches!(operation, HostOperation::NegotiateProtected) {
        ensure!(
            status.success()
                && response["profile"] == super::PROTECTED_PROFILE
                && response["status"] == "observed"
                && response["count"].as_u64().is_some()
                && response["freshAdmission"] == true,
            "fresh protected admission unavailable"
        );
        return Ok(response);
    }
    if matches!(operation, HostOperation::Events(_)) {
        if status.success() {
            ensure!(response["profile"].is_string(), "expected event page");
            return Ok(response);
        }
        ensure!(status.code() == Some(5), "unexpected event reader exit");
        return Err(super::events::host_error(&response));
    }
    if !status.success() {
        if matches!(
            operation,
            HostOperation::Adopt(..) | HostOperation::Lookup | HostOperation::Inspect
        ) && status.code() == Some(4)
            && terminated(&response)
        {
            return Err(LookupFailure::Terminated(response).into());
        }
        if matches!(operation, HostOperation::Lookup | HostOperation::Inspect) {
            if status.code() == Some(5) && response == serde_json::json!({"status":"not_found"}) {
                return Err(LookupFailure::NotFound.into());
            }
            if status.code() == Some(4)
                && response["status"] == "indeterminate"
                && response["executionId"].is_string()
                && response.as_object().is_some_and(|o| o.len() == 2)
            {
                return Err(LookupFailure::Indeterminate.into());
            }
        }
        anyhow::bail!("consumer refused");
    }
    if matches!(
        operation,
        HostOperation::Negotiate | HostOperation::NegotiatePair(_)
    ) {
        let recognized = match operation {
            HostOperation::Negotiate => {
                response["profile"] == super::PROFILE && response["count"].as_u64().is_some()
            }
            HostOperation::NegotiatePair(profile) => {
                response["profile"] == profile
                    && response["counts"].as_array().is_some_and(|counts| {
                        counts.len() == 2 && counts.iter().all(|v| v.as_u64().is_some())
                    })
                    && if super::catalog(profile).is_some() {
                        super::RoleCatalog::parse(profile, &response["workerEnrollment"]).is_ok()
                    } else {
                        super::Workers::parse(&response["workerEnrollment"]).is_ok()
                    }
            }
            _ => false,
        };
        ensure!(
            recognized
                && response["status"] == "observed"
                && response["audience"] == "psyche.automation.v1"
                && response["freshAdmission"] == super::HOST_ADMISSION,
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
    if matches!(operation, HostOperation::Inspect) {
        let receipt = match response["status"].as_str() {
            Some("verified") => {
                let id = response["receiptId"]
                    .as_str()
                    .context("consumer receipt id missing")?;
                ensure!(
                    !id.is_empty() && id.len() <= 256,
                    "invalid stored receipt id"
                );
                Some(id)
            }
            _ => {
                ensure!(
                    response["receiptId"].is_null(),
                    "unexpected stored receipt id"
                );
                None
            }
        };
        let mut inspected = serde_json::json!({"result":response["result"],"receiptId":receipt});
        if let Some(commitment) = response.get("protectedStepDigest") {
            ensure!(
                commitment
                    .as_str()
                    .and_then(|v| v.strip_prefix("sha256:"))
                    .is_some_and(|v| v.len() == 64
                        && v.bytes()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
                "invalid protected parent commitment"
            );
            inspected["protectedStepDigest"] = commitment.clone();
        }
        return Ok(inspected);
    }
    Ok(response["result"].clone())
}
