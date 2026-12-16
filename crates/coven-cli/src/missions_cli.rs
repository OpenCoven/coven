//! `coven missions`: submit, read, watch and cancel one familiar mission (#1313),
//! and list the runtime envelopes a mission may name.
//!
//! Every command calls the running daemon over its owner-only socket or pipe
//! through `coven_client::DaemonClient`. None uses the in-process action path,
//! whose no-op session runtime would record a launch that never happened. The
//! commands print the daemon's own JSON and decide nothing about the mission:
//! the daemon validates the payload, binds the principal from the transport,
//! and projects the state.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::Subcommand;
use coven_client::{ClientError, DaemonClient, DaemonEndpoint};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const ACTIONS_PATH: &str = "/api/v1/actions";
const CAPABILITIES_PATH: &str = "/api/v1/capabilities";
const ENVELOPE_ACTION: &str = "coven.automations.command.v1";
const GET_ACTION: &str = "coven.automations.mission.get.v1";
const SCHEMA_VERSION: &str = "coven.automations.v1";
/// Recorded as the command's origin. It grants nothing: the daemon takes the
/// mission's principal from the owner-only transport.
const ORIGIN_PRINCIPAL: &str = "principal:coven-cli";
/// A submit payload is at most 32 KiB of prompt plus small bounded fields.
const MAX_PAYLOAD_BYTES: u64 = 64 * 1024;
/// Exit status when a command may have been applied and no answer proved it.
pub(crate) const EXIT_OUTCOME_UNKNOWN: i32 = 3;

#[derive(Subcommand, Debug)]
pub(crate) enum MissionsCommand {
    /// Read the store principal through authenticated owner IPC.
    Owner {
        #[arg(long)]
        json: bool,
    },
    /// Permanently fence one verified stopped attempt. Its outcome remains unknown.
    Recover {
        mission_id: String,
        #[arg(long)]
        attempt_id: String,
        #[arg(long)]
        evidence_digest: String,
        #[arg(long, required = true)]
        fence_stopped_attempt: bool,
        #[arg(long)]
        adoption_key: String,
        #[arg(long)]
        json: bool,
    },
    /// Inspect a mission's bounded diagnosis under the reviewed store owner.
    Inspect {
        mission_id: String,
        #[arg(long)]
        json: bool,
    },
    /// Open one mission's retained and verified Markdown report.
    Report {
        mission_id: String,
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Submit one mission from a JSON payload; `--json -` reads standard input")]
    Submit {
        /// The submit payload: a file path, or `-` for standard input.
        #[arg(long, value_name = "PATH|-")]
        json: PathBuf,
        /// Idempotency key, 8-200 characters of [A-Za-z0-9._:-]. Generated when absent.
        #[arg(long, value_name = "KEY")]
        adoption_key: Option<String>,
        /// Correlation id recorded with the command.
        #[arg(long, value_name = "ID")]
        correlation_id: Option<String>,
    },
    #[command(about = "Print one mission's current view")]
    Get {
        mission_id: String,
        /// Print the daemon's JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Cancel one mission")]
    Cancel {
        mission_id: String,
        /// Why the mission is being cancelled, at most 500 characters.
        #[arg(long)]
        reason: Option<String>,
        /// Idempotency key for this cancel. Generated when absent.
        #[arg(long, value_name = "KEY")]
        adoption_key: Option<String>,
        /// Print the daemon's JSON instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Print each new view of one mission until it is terminal")]
    Watch {
        mission_id: String,
        /// Wait between reads, in milliseconds (100-60000).
        #[arg(long, default_value_t = 1_000, value_parser = clap::value_parser!(u64).range(100..=60_000))]
        interval_ms: u64,
        /// Print each view as one JSON line instead of a summary line.
        #[arg(long)]
        json: bool,
    },
    #[command(about = "Print the runtime envelopes the running daemon accepts for missions")]
    Envelopes {
        /// Print the daemon's JSON instead of one line per envelope.
        #[arg(long)]
        json: bool,
    },
}

/// The command printed its result, and its exit status says what kind it was.
#[derive(Debug)]
pub(crate) struct MissionsExit(pub(crate) i32);

impl fmt::Display for MissionsExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the mission command exited with status {}", self.0)
    }
}

impl std::error::Error for MissionsExit {}

pub(crate) fn run(command: MissionsCommand, expected_principal: Option<String>) -> Result<()> {
    let home = crate::paths::coven_home_dir()?;
    let mut daemon = Daemon::connect(&home, expected_principal)?;
    let stdout = &mut io::stdout().lock();
    match command {
        MissionsCommand::Owner { json } => {
            let body = json!({"action": crate::automations::missions::OWNER_ACTION});
            let owner = daemon.read_action(body, "")?;
            if json {
                writeln!(stdout, "{owner}")?;
            } else {
                writeln!(
                    stdout,
                    "{}",
                    owner["principalId"].as_str().context("missing owner")?
                )?;
            }
            Ok(())
        }
        MissionsCommand::Recover {
            mission_id,
            attempt_id,
            evidence_digest,
            adoption_key,
            fence_stopped_attempt,
            json: _,
        } => {
            anyhow::ensure!(
                fence_stopped_attempt,
                "explicit fence confirmation required"
            );
            mission_id_for(&adoption_key)?;
            let principal = daemon
                .expected
                .as_deref()
                .context("recovery needs --expected-principal")?;
            let command = "mission.recover.v1";
            let body = json!({"action":ENVELOPE_ACTION,"envelope":{"schemaVersion":SCHEMA_VERSION,"command":command,
                "adoptionKey":adoption_key,"origin":origin(None),
                "intent":{"statement":"Fence one verified stopped attempt without resolving its outcome."},
                "payload":{"missionId":mission_id,"attemptId":attempt_id,"expectedPrincipalId":principal,
                    "evidenceDigest":evidence_digest,"disposition":"fence_stopped_attempt"}}});
            finish_command(
                daemon.send(&body),
                command,
                &adoption_key,
                Some(&mission_id),
                stdout,
            )
        }
        MissionsCommand::Inspect { mission_id, json } => {
            let expected = daemon
                .expected
                .clone()
                .context("inspection needs --expected-principal")?;
            let body = json!({"action":GET_ACTION,"missionId":mission_id,"inspection":true});
            let info = daemon
                .read_action(body, &mission_id)
                .map_err(|e| read_failed(e, json, stdout))?;
            if info["missionId"] != mission_id
                || info["principalId"] != expected
                || info["inspectionVersion"] != 1
            {
                bail!("unsupported mission inspection or identity mismatch");
            }
            if json {
                writeln!(stdout, "{info}")?;
            } else {
                writeln!(
                    stdout,
                    "{}  {}  {}",
                    mission_id,
                    info["cause"].as_str().unwrap_or("unknown"),
                    info["action"].as_str().unwrap_or("inspect_store")
                )?;
            }
            Ok(())
        }
        MissionsCommand::Report { mission_id, json } => {
            if daemon.expected.is_none() {
                bail!("a report needs --expected-principal");
            }
            let body = json!({"action": crate::automations::missions::REPORT_ACTION,"missionId":mission_id});
            let result = daemon
                .read_action(body, &mission_id)
                .map_err(|e| read_failed(e, json, stdout))?;
            if result["missionId"] != mission_id
                || result["principalId"].as_str() != daemon.expected.as_deref()
            {
                bail!("report identity mismatch");
            }
            if json {
                writeln!(stdout, "{result}")?;
            } else {
                writeln!(
                    stdout,
                    "{}",
                    result["content"]
                        .as_str()
                        .context("missing report content")?
                )?;
            }
            Ok(())
        }
        MissionsCommand::Submit {
            json,
            adoption_key,
            correlation_id,
        } => {
            let payload = read_payload(&json)?;
            let key = adoption_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let body = submit_request(payload, &key, correlation_id.as_deref())?;
            let mission_id = mission_id_for(&key)?;
            finish_command(
                daemon.send(&body),
                "mission.submit.v1",
                &key,
                Some(&mission_id),
                stdout,
            )
        }
        MissionsCommand::Cancel {
            mission_id,
            reason,
            adoption_key,
            json,
        } => {
            let key = adoption_key.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let body = cancel_request(&mission_id, reason.as_deref(), &key)?;
            let answer = daemon.send(&body);
            if json {
                finish_command(answer, "mission.cancel.v1", &key, None, stdout)
            } else {
                finish_summary(answer, "mission.cancel.v1", &key, stdout)
            }
        }
        MissionsCommand::Get { mission_id, json } => {
            let view = read_view(&mut daemon, &mission_id)
                .map_err(|error| read_failed(error, json, stdout))?;
            print_view(&view, json, stdout)
        }
        MissionsCommand::Watch {
            mission_id,
            interval_ms,
            json,
        } => watch(
            || read_view(&mut daemon, &mission_id),
            Duration::from_millis(interval_ms),
            json,
            stdout,
        ),
        MissionsCommand::Envelopes { json } => {
            let envelopes = daemon.envelopes()?;
            print_envelopes(&envelopes, json, stdout)
        }
    }
}

/// The running daemon, reached over its owner-only transport.
struct Daemon {
    client: DaemonClient,
    expected: Option<String>,
}

impl Daemon {
    fn connect(home: &Path, expected: Option<String>) -> Result<Self> {
        let endpoint = DaemonEndpoint::discover(home).map_err(|error| {
            anyhow!(
                "no running Coven daemon was found ({error}); start it with `coven daemon start`"
            )
        })?;
        Ok(Self {
            client: DaemonClient::new(endpoint),
            expected,
        })
    }

    fn send(&mut self, body: &Value) -> Delivery {
        let mut request = body.clone();
        if let Some(owner) = &self.expected {
            request["expectedPrincipalId"] = json!(owner);
        }
        match self
            .client
            .request_json("POST", ACTIONS_PATH, Some(&request))
        {
            Ok(response) => Delivery::Answered {
                status: response.status,
                body: response.body,
            },
            Err(error) if error.request_was_definitely_not_sent() => Delivery::NotSent(error),
            Err(error) => Delivery::Unknown(error),
        }
    }

    fn read_action(&mut self, body: Value, id: &str) -> Result<Value> {
        match self.send(&body) {
            Delivery::Answered {
                status,
                body: bytes,
            } => {
                let wrapper: Value = serde_json::from_slice(&bytes)?;
                if wrapper["action"] != body["action"] {
                    bail!("unexpected daemon action");
                }
                if status != 200 || wrapper["ok"] != true {
                    let error = wrapper
                        .get("error")
                        .filter(|e| e["code"].is_string())
                        .context("untyped read refusal")?;
                    bail!(MissionRefused {
                        mission_id: id.to_owned(),
                        error: error.clone()
                    });
                }
                wrapper
                    .get("result")
                    .cloned()
                    .context("missing action result")
            }
            Delivery::NotSent(e) | Delivery::Unknown(e) => Err(anyhow!(e)),
        }
    }

    /// The envelopes the daemon's capability catalog advertises for missions.
    fn envelopes(&mut self) -> Result<Value> {
        let response = self
            .client
            .request_json("GET", CAPABILITIES_PATH, None)
            .map_err(|error| anyhow!(error).context("failed to read the daemon's capabilities"))?;
        catalog_envelopes(response.status, &response.body)
    }
}

/// The mission envelopes in a capability catalog answer, as
/// `{"envelopes": [{id, descriptorDigest}]}`. A daemon from before the
/// advertisement has no `missionEnvelopes`, and nothing is guessed for it.
fn catalog_envelopes(status: u16, body: &[u8]) -> Result<Value> {
    if status != 200 {
        bail!("the daemon refused the capability read with HTTP status {status}");
    }
    let catalog: Value = serde_json::from_slice(body)
        .context("the daemon's capability catalog was not valid JSON")?;
    let automations = catalog
        .get("capabilities")
        .and_then(Value::as_array)
        .and_then(|capabilities| {
            capabilities
                .iter()
                .find(|capability| capability.get("id") == Some(&json!("coven.automations")))
        })
        .context("the daemon's capability catalog has no coven.automations entry")?;
    let envelopes = automations.get("missionEnvelopes").context(
        "the running daemon does not advertise mission envelopes; restart it after updating Coven",
    )?;
    let well_formed = envelopes.as_array().is_some_and(|envelopes| {
        envelopes.iter().all(|envelope| {
            let digest = &envelope["descriptorDigest"];
            envelope["id"]
                .as_str()
                .is_some_and(|id| (1..=64).contains(&id.len()))
                && digest["algorithm"] == "sha256"
                && digest["canonicalization"] == "jcs-rfc8785"
                && digest["value"].as_str().is_some_and(|value| {
                    value.len() == 64
                        && value
                            .bytes()
                            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                })
        })
    });
    if !well_formed {
        bail!("the daemon advertised a malformed mission envelope list");
    }
    Ok(json!({ "envelopes": envelopes }))
}

fn print_envelopes(envelopes: &Value, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        writeln!(out, "{}", serde_json::to_string(envelopes)?)?;
    } else {
        for envelope in envelopes["envelopes"].as_array().into_iter().flatten() {
            writeln!(
                out,
                "{} sha256:{}",
                envelope["id"].as_str().unwrap_or("?"),
                envelope["descriptorDigest"]["value"]
                    .as_str()
                    .unwrap_or("?")
            )?;
        }
    }
    out.flush()?;
    Ok(())
}

/// What happened to one request.
enum Delivery {
    Answered {
        status: u16,
        body: Vec<u8>,
    },
    /// The transport proved nothing was sent.
    NotSent(ClientError),
    /// The request may have reached the daemon, and no answer arrived.
    Unknown(ClientError),
}

fn read_payload(source: &Path) -> Result<Value> {
    let mut bytes = Vec::new();
    if source == Path::new("-") {
        io::stdin()
            .lock()
            .take(MAX_PAYLOAD_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("failed to read the mission payload from standard input")?;
    } else {
        std::fs::File::open(source)
            .with_context(|| format!("failed to open the mission payload {}", source.display()))?
            .take(MAX_PAYLOAD_BYTES + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("failed to read the mission payload {}", source.display()))?;
    }
    if bytes.len() as u64 > MAX_PAYLOAD_BYTES {
        bail!("the mission payload is over {MAX_PAYLOAD_BYTES} bytes");
    }
    let payload: Value =
        serde_json::from_slice(&bytes).context("the mission payload is not valid JSON")?;
    if !payload.is_object() {
        bail!("the mission payload must be a JSON object");
    }
    Ok(payload)
}

fn valid_adoption_key(key: &str) -> bool {
    (8..=200).contains(&key.len())
        && key.as_bytes()[0].is_ascii_alphanumeric()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

/// The id the daemon assigns to the submit with this adoption key:
/// `mission-` and the first 32 hex digits of SHA-256 over the key.
pub(crate) fn mission_id_for(adoption_key: &str) -> Result<String> {
    if !valid_adoption_key(adoption_key) {
        bail!("the adoption key must be 8-200 characters of [A-Za-z0-9._:-], starting with a letter or digit");
    }
    let digest = Sha256::digest(adoption_key.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("mission-{}", &hex[..32]))
}

fn origin(correlation_id: Option<&str>) -> Value {
    let mut origin = json!({ "principal": { "principalId": ORIGIN_PRINCIPAL }, "channel": "cli" });
    if let Some(correlation_id) = correlation_id {
        origin["correlationId"] = json!(correlation_id);
    }
    origin
}

fn submit_request(
    payload: Value,
    adoption_key: &str,
    correlation_id: Option<&str>,
) -> Result<Value> {
    mission_id_for(adoption_key)?;
    // The task statement is the human intent the envelope records; the daemon
    // validates it with the rest of the payload.
    let statement = payload
        .pointer("/task/statement")
        .and_then(Value::as_str)
        .context("the mission payload needs task.statement")?
        .to_owned();
    Ok(json!({
        "action": ENVELOPE_ACTION,
        "envelope": {
            "schemaVersion": SCHEMA_VERSION,
            "command": "mission.submit.v1",
            "adoptionKey": adoption_key,
            "origin": origin(correlation_id),
            "intent": { "statement": statement },
            "payload": payload,
        },
    }))
}

fn cancel_request(mission_id: &str, reason: Option<&str>, adoption_key: &str) -> Result<Value> {
    mission_id_for(adoption_key)?;
    let reason = reason.map(str::trim).filter(|reason| !reason.is_empty());
    let mut payload = json!({ "missionId": mission_id });
    if let Some(reason) = reason {
        payload["reason"] = json!(reason);
    }
    Ok(json!({
        "action": ENVELOPE_ACTION,
        "envelope": {
            "schemaVersion": SCHEMA_VERSION,
            "command": "mission.cancel.v1",
            "adoptionKey": adoption_key,
            "origin": origin(None),
            "intent": { "statement": reason.map_or_else(|| format!("Cancel {mission_id}."), str::to_owned) },
            "payload": payload,
        },
    }))
}

/// How a command answer reads.
#[derive(Debug, PartialEq)]
enum Answer {
    /// `committed` or `replayed`: the command response, as the daemon sent it.
    Applied(Value),
    /// A typed refusal, shaped as a command response; nothing was committed.
    Refused(Value),
}

/// Reads the daemon's answer to a command envelope, or `None` when the answer
/// does not prove what happened.
fn command_answer(status: u16, body: &[u8], command: &str, adoption_key: &str) -> Option<Answer> {
    let wrapper: Value = serde_json::from_slice(body).ok()?;
    if wrapper.get("action")?.as_str()? != ENVELOPE_ACTION {
        return None;
    }
    let refused_wrapper = wrapper.get("ok") == Some(&json!(false))
        && wrapper.get("accepted") == Some(&json!(false))
        && wrapper.get("status") == Some(&json!("rejected"));
    let response = match wrapper.get("result") {
        Some(Value::Object(_)) => wrapper["result"].clone(),
        // Refused before the envelope was read, such as by the owner-only gate.
        None | Some(Value::Null) if refused_wrapper && status >= 400 => {
            let error = wrapper.get("error")?.clone();
            error.get("code")?.as_str()?;
            return Some(Answer::Refused(json!({
                "schemaVersion": SCHEMA_VERSION,
                "command": command,
                "adoptionKey": adoption_key,
                "outcome": "rejected",
                "error": error,
            })));
        }
        _ => return None,
    };
    if response.get("command")?.as_str()? != command
        || response.get("adoptionKey")?.as_str()? != adoption_key
    {
        return None;
    }
    match response.get("outcome")?.as_str()? {
        "committed" | "replayed" if status == 200 && wrapper.get("ok") == Some(&json!(true)) => {
            response.get("result")?.as_object()?;
            Some(Answer::Applied(response))
        }
        "rejected" if status >= 400 && refused_wrapper => {
            response.get("error")?.get("code")?.as_str()?;
            Some(Answer::Refused(response))
        }
        _ => None,
    }
}

/// Prints a command answer as JSON and turns it into the exit status.
fn finish_command(
    sent: Delivery,
    command: &str,
    adoption_key: &str,
    mission_id: Option<&str>,
    out: &mut impl Write,
) -> Result<()> {
    let answer = match sent {
        Delivery::Answered { status, body } => command_answer(status, &body, command, adoption_key),
        Delivery::NotSent(error) => {
            return Err(anyhow!(error).context(format!("{command} was not sent; nothing changed")))
        }
        Delivery::Unknown(_) => None,
    };
    match answer {
        Some(Answer::Applied(response)) => {
            writeln!(out, "{}", serde_json::to_string(&response)?)?;
            Ok(())
        }
        Some(Answer::Refused(response)) => {
            writeln!(out, "{}", serde_json::to_string(&response)?)?;
            Err(MissionsExit(1).into())
        }
        None => {
            let mut unknown =
                json!({ "outcome": "unknown", "command": command, "adoptionKey": adoption_key });
            if let Some(mission_id) = mission_id {
                unknown["missionId"] = json!(mission_id);
            }
            writeln!(out, "{}", serde_json::to_string(&unknown)?)?;
            eprintln!(
                "coven: the daemon may have applied {command}; send it again with --adoption-key {adoption_key} to learn the outcome"
            );
            Err(MissionsExit(EXIT_OUTCOME_UNKNOWN).into())
        }
    }
}

fn finish_summary(
    sent: Delivery,
    command: &str,
    adoption_key: &str,
    out: &mut impl Write,
) -> Result<()> {
    let mut json_line = Vec::new();
    let result = finish_command(sent, command, adoption_key, None, &mut json_line);
    let response: Value = serde_json::from_slice(&json_line).unwrap_or(Value::Null);
    if let Some(outcome) = response
        .pointer("/result/cancellation/outcome")
        .and_then(Value::as_str)
    {
        let state = response
            .pointer("/result/mission/state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        writeln!(out, "cancellation {outcome}; mission {state}")?;
    } else if let Some(code) = response.pointer("/error/code").and_then(Value::as_str) {
        writeln!(out, "refused: {code}")?;
    } else {
        out.write_all(&json_line)?;
    }
    result
}

/// Reads one mission's view through the flat read action.
fn read_view(daemon: &mut Daemon, mission_id: &str) -> Result<Value> {
    let body = json!({ "action": GET_ACTION, "missionId": mission_id });
    match daemon.send(&body) {
        Delivery::Answered { status, body } => view_answer(status, &body, mission_id),
        Delivery::NotSent(error) | Delivery::Unknown(error) => {
            Err(anyhow!(error).context("failed to read the mission from the daemon"))
        }
    }
}

/// The view from a read answer, or an error naming the daemon's refusal code.
fn view_answer(status: u16, body: &[u8], mission_id: &str) -> Result<Value> {
    let wrapper: Value =
        serde_json::from_slice(body).context("the daemon's answer was not valid JSON")?;
    if wrapper.get("action").and_then(Value::as_str) != Some(GET_ACTION) {
        bail!("the daemon's answer was not a mission read");
    }
    if status != 200 || wrapper.get("ok") != Some(&json!(true)) {
        let error = wrapper
            .get("error")
            .filter(|error| error.get("code").and_then(Value::as_str).is_some())
            .context("the daemon refused the read without a typed error")?;
        bail!(MissionRefused {
            mission_id: mission_id.to_owned(),
            error: error.clone(),
        });
    }
    let view = wrapper.get("result").cloned().unwrap_or(Value::Null);
    if view.get("missionId").and_then(Value::as_str) != Some(mission_id)
        || view.get("revision").and_then(Value::as_u64).is_none()
        || view.get("terminal").and_then(Value::as_bool).is_none()
    {
        bail!("the daemon's answer was not this mission's view");
    }
    Ok(view)
}

/// The daemon refused a mission read with this typed error.
#[derive(Debug)]
struct MissionRefused {
    mission_id: String,
    error: Value,
}

impl MissionRefused {
    fn code(&self) -> &str {
        self.error["code"].as_str().unwrap_or("?")
    }
}

impl fmt::Display for MissionRefused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "the daemon refused the mission read: {}", self.code())
    }
}

impl std::error::Error for MissionRefused {}

/// Under `--json`, a typed read refusal is printed on standard output as
/// `{"missionId", "error"}` with the daemon's own error, as a command's refusal
/// is, and the command exits 1. Any other failure prints nothing there.
fn read_failed(error: anyhow::Error, json: bool, out: &mut impl Write) -> anyhow::Error {
    let Some(refused) = error.downcast_ref::<MissionRefused>().filter(|_| json) else {
        return error;
    };
    let line = json!({ "missionId": refused.mission_id, "error": refused.error });
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => MissionsExit(1).into(),
        Err(write) => write.into(),
    }
}

fn print_view(view: &Value, json: bool, out: &mut impl Write) -> Result<()> {
    if json {
        writeln!(out, "{}", serde_json::to_string(view)?)?;
    } else {
        let field = |name: &str| view.get(name).and_then(Value::as_str).unwrap_or("?");
        let mut line = format!(
            "{} {} (revision {})",
            field("missionId"),
            field("state"),
            view.get("revision").and_then(Value::as_u64).unwrap_or(0)
        );
        if let Some(reason) = view.get("reason").and_then(Value::as_str) {
            line.push_str(&format!(": {reason}"));
        }
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(())
}

/// Prints each changed view and returns after the first terminal one. Compare
/// the whole view so older daemons that reused a revision for cancellation
/// still show that transition. A failed read ends the watch; rerun to resume.
fn watch(
    mut read: impl FnMut() -> Result<Value>,
    interval: Duration,
    json: bool,
    out: &mut impl Write,
) -> Result<()> {
    let mut shown = None;
    loop {
        let view = read().map_err(|error| read_failed(error, json, out))?;
        view.get("revision")
            .and_then(Value::as_u64)
            .context("the daemon's view has no revision")?;
        if shown.as_ref() != Some(&view) {
            print_view(&view, json, out)?;
        }
        if view.get("terminal") == Some(&json!(true)) {
            return Ok(());
        }
        shown = Some(view);
        thread::sleep(interval);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "adopt:mission:0001";

    fn payload() -> Value {
        json!({
            "familiar": { "rootId": format!("familiar:{}", "a".repeat(32)), "revisionId": format!("familiar-revision:{}:3", "a".repeat(32)) },
            "envelope": { "id": "r0-read.2", "descriptorDigest": { "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": "b".repeat(64) } },
            "project": { "cwd": "/work/project" },
            "task": { "statement": "Diagnose the failing build", "prompt": "Read the last CI log." },
            "limits": { "timeoutMinutes": 10 },
            "validUntil": "2026-10-18T12:10:00.000Z",
        })
    }

    fn view(revision: u64, state: &str, terminal: bool) -> Value {
        json!({ "missionId": mission_id_for(KEY).unwrap(), "revision": revision, "state": state, "terminal": terminal })
    }

    #[test]
    fn mission_ids_match_the_sdk_derivation() {
        // The same vector the SDK client pins (OpenCoven/sdk#351).
        assert_eq!(
            mission_id_for(KEY).unwrap(),
            "mission-b22855c15769da95a4e6b688337a6fb2"
        );
        for bad in [
            "short",
            " adopt:mission:0001",
            "adopt/mission/0001",
            &"x".repeat(201),
        ] {
            assert!(mission_id_for(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn submit_wraps_the_payload_in_one_spec_envelope() {
        let request = submit_request(payload(), KEY, Some("chat-turn-7")).unwrap();
        assert_eq!(
            request,
            json!({
                "action": "coven.automations.command.v1",
                "envelope": {
                    "schemaVersion": "coven.automations.v1",
                    "command": "mission.submit.v1",
                    "adoptionKey": KEY,
                    "origin": { "principal": { "principalId": "principal:coven-cli" }, "channel": "cli", "correlationId": "chat-turn-7" },
                    "intent": { "statement": "Diagnose the failing build" },
                    "payload": payload(),
                },
            })
        );
        let mut missing = payload();
        missing["task"].as_object_mut().unwrap().remove("statement");
        assert!(submit_request(missing, KEY, None).is_err());
        assert!(submit_request(payload(), "bad key", None).is_err());
    }

    #[test]
    fn cancel_records_the_trimmed_reason_as_its_intent() {
        let id = mission_id_for(KEY).unwrap();
        let request =
            cancel_request(&id, Some("  User stopped it. "), "adopt:cancel:0001").unwrap();
        assert_eq!(
            request["envelope"]["intent"]["statement"],
            "User stopped it."
        );
        assert_eq!(
            request["envelope"]["payload"],
            json!({ "missionId": id, "reason": "User stopped it." })
        );
        let bare = cancel_request(&id, None, "adopt:cancel:0001").unwrap();
        assert_eq!(
            bare["envelope"]["intent"]["statement"],
            format!("Cancel {id}.")
        );
        assert_eq!(bare["envelope"]["payload"], json!({ "missionId": id }));
    }

    fn wrapper(status: &str, ok: bool, result: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "ok": ok, "accepted": ok, "action": ENVELOPE_ACTION, "status": status, "result": result })).unwrap()
    }

    #[test]
    fn command_answers_are_read_only_when_they_prove_the_outcome() {
        let committed = json!({ "schemaVersion": SCHEMA_VERSION, "command": "mission.submit.v1", "adoptionKey": KEY, "outcome": "committed", "result": { "missionId": "m" } });
        assert_eq!(
            command_answer(
                200,
                &wrapper("completed", true, committed.clone()),
                "mission.submit.v1",
                KEY
            ),
            Some(Answer::Applied(committed.clone()))
        );
        // Another key's answer, another command's, or a 200 that is not ok prove nothing.
        assert_eq!(
            command_answer(
                200,
                &wrapper("completed", true, committed.clone()),
                "mission.submit.v1",
                "adopt:other:0001"
            ),
            None
        );
        assert_eq!(
            command_answer(
                200,
                &wrapper("completed", true, committed.clone()),
                "mission.cancel.v1",
                KEY
            ),
            None
        );
        assert_eq!(
            command_answer(502, b"bad gateway", "mission.submit.v1", KEY),
            None
        );

        let refused = json!({ "schemaVersion": SCHEMA_VERSION, "command": "mission.submit.v1", "adoptionKey": KEY, "outcome": "rejected", "error": { "code": "CONCURRENCY_LIMIT", "httpStatus": 429 } });
        assert_eq!(
            command_answer(
                429,
                &wrapper("rejected", false, refused.clone()),
                "mission.submit.v1",
                KEY
            ),
            Some(Answer::Refused(refused))
        );
        let gate = serde_json::to_vec(&json!({ "ok": false, "accepted": false, "action": ENVELOPE_ACTION, "status": "rejected", "error": { "code": "AUTHORITY_REQUIRED", "httpStatus": 403 } })).unwrap();
        assert_eq!(
            command_answer(403, &gate, "mission.submit.v1", KEY),
            Some(Answer::Refused(
                json!({ "schemaVersion": SCHEMA_VERSION, "command": "mission.submit.v1", "adoptionKey": KEY, "outcome": "rejected", "error": { "code": "AUTHORITY_REQUIRED", "httpStatus": 403 } })
            ))
        );
    }

    #[test]
    fn an_unknown_outcome_prints_the_key_and_mission_id_and_exits_three() {
        let mut out = Vec::new();
        let error = finish_command(
            Delivery::Answered {
                status: 502,
                body: b"bad gateway".to_vec(),
            },
            "mission.submit.v1",
            KEY,
            Some("mission-b22855c15769da95a4e6b688337a6fb2"),
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<MissionsExit>().map(|exit| exit.0),
            Some(EXIT_OUTCOME_UNKNOWN)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "outcome": "unknown", "command": "mission.submit.v1", "adoptionKey": KEY, "missionId": "mission-b22855c15769da95a4e6b688337a6fb2" })
        );
    }

    #[test]
    fn reads_return_this_missions_view_or_the_typed_refusal() {
        let id = mission_id_for(KEY).unwrap();
        let ok = serde_json::to_vec(&json!({ "ok": true, "accepted": true, "action": GET_ACTION, "status": "completed", "result": view(2, "running", false) })).unwrap();
        assert_eq!(
            view_answer(200, &ok, &id).unwrap(),
            view(2, "running", false)
        );
        assert!(view_answer(200, &ok, &format!("mission-{}", "0".repeat(32))).is_err());
        let missing = serde_json::to_vec(&json!({ "ok": false, "accepted": false, "action": GET_ACTION, "status": "rejected", "error": { "code": "NOT_FOUND", "httpStatus": 404 } })).unwrap();
        let error = view_answer(404, &missing, &id).unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<MissionRefused>()
                .map(MissionRefused::code),
            Some("NOT_FOUND")
        );

        // With --json the refusal is printed, so a client can tell NOT_FOUND
        // from a daemon it never reached; without it, nothing is printed.
        let mut out = Vec::new();
        let exit = read_failed(view_answer(404, &missing, &id).unwrap_err(), true, &mut out);
        assert_eq!(
            exit.downcast_ref::<MissionsExit>().map(|exit| exit.0),
            Some(1)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "missionId": id, "error": { "code": "NOT_FOUND", "httpStatus": 404 } })
        );
        let mut quiet = Vec::new();
        let error = read_failed(
            view_answer(404, &missing, &id).unwrap_err(),
            false,
            &mut quiet,
        );
        assert!(error.downcast_ref::<MissionRefused>().is_some());
        assert!(quiet.is_empty());
        let unreached = read_failed(anyhow!("no running Coven daemon"), true, &mut quiet);
        assert!(unreached.downcast_ref::<MissionsExit>().is_none());
        assert!(quiet.is_empty());
    }

    #[test]
    fn unfamiliar_read_actions_do_not_change_mission_envelope_discovery() {
        let envelope = json!({
            "id": "r0-read.2",
            "descriptorDigest": {
                "algorithm": "sha256",
                "canonicalization": "jcs-rfc8785",
                "value": "3".repeat(64),
            },
        });
        let mut catalog = json!({
            "capabilities": [
                { "id": "coven.future", "actions": ["coven.future.read.v1"] },
                {
                    "id": "coven.automations",
                    "actions": [
                        "coven.automations.schedule.preview.v1",
                        GET_ACTION,
                        "coven.automations.run.reconcile.preview.v1",
                        "coven.automations.future.read.v9",
                    ],
                    "futureField": true,
                    "missionEnvelopes": [envelope],
                },
            ],
        });
        let read = |catalog: &Value| catalog_envelopes(200, &serde_json::to_vec(catalog).unwrap());
        assert_eq!(read(&catalog).unwrap(), json!({ "envelopes": [envelope] }));

        // Advertising actions alone cannot establish a usable envelope.
        let automations = &mut catalog["capabilities"][1];
        automations
            .as_object_mut()
            .unwrap()
            .remove("missionEnvelopes");
        assert!(read(&catalog).is_err());
        catalog["capabilities"][1]["missionEnvelopes"] = json!([{ "id": "r0-read.2" }]);
        assert!(read(&catalog).is_err());
    }

    #[test]
    fn envelopes_are_read_from_the_catalog_and_never_guessed() {
        let digest = json!({ "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": "3".repeat(64) });
        let catalog = |automations: Value| {
            serde_json::to_vec(&json!({ "capabilities": [
                { "id": "coven.control.actions", "actions": [] },
                automations,
            ] }))
            .unwrap()
        };
        let advertised = catalog(json!({
            "id": "coven.automations",
            "missionEnvelopes": [{ "id": "r0-read.2", "descriptorDigest": digest }],
        }));
        let envelopes = catalog_envelopes(200, &advertised).unwrap();
        assert_eq!(
            envelopes,
            json!({ "envelopes": [{ "id": "r0-read.2", "descriptorDigest": digest }] })
        );
        let mut out = Vec::new();
        print_envelopes(&envelopes, false, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("r0-read.2 sha256:{}\n", "3".repeat(64))
        );

        // A daemon from before the advertisement, a refusal, and a malformed
        // list all fail; none becomes an empty or invented list.
        let older = catalog(json!({ "id": "coven.automations", "actions": [] }));
        assert!(catalog_envelopes(200, &older).is_err());
        assert!(catalog_envelopes(503, &advertised).is_err());
        for bad in [
            json!({ "id": "r0-read.2", "descriptorDigest": { "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": "3".repeat(63) } }),
            json!({ "id": "r0-read.2", "descriptorDigest": { "algorithm": "sha256", "canonicalization": "jcs-rfc8785", "value": "A".repeat(64) } }),
            json!({ "id": "r0-read.2", "descriptorDigest": { "algorithm": "sha512", "canonicalization": "jcs-rfc8785", "value": "3".repeat(64) } }),
            json!({ "id": "", "descriptorDigest": digest }),
        ] {
            let malformed =
                catalog(json!({ "id": "coven.automations", "missionEnvelopes": [bad] }));
            assert!(catalog_envelopes(200, &malformed).is_err(), "{bad}");
        }
    }

    #[test]
    fn watch_prints_each_new_revision_once_and_stops_at_terminal() {
        let mut views = vec![
            view(1, "queued", false),
            view(1, "queued", false),
            view(2, "running", false),
            view(3, "unavailable", true),
        ]
        .into_iter();
        let mut out = Vec::new();
        watch(
            || views.next().context("read past the end"),
            Duration::ZERO,
            false,
            &mut out,
        )
        .unwrap();
        let id = mission_id_for(KEY).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{id} queued (revision 1)\n{id} running (revision 2)\n{id} unavailable (revision 3)\n")
        );
        assert!(views.next().is_none());
    }

    #[test]
    fn watch_prints_a_changed_cancellation_view_at_the_same_revision() {
        let running = view(2, "running", false);
        let mut cancelling = view(2, "cancelling", false);
        cancelling["cancellation"] = json!({
            "cancellationId": "mc:pending-cancellation",
            "requestedAt": "2026-10-18T12:01:00.000Z",
            "outcome": "pending",
        });
        let terminal = view(3, "cancelled", true);
        let mut views = vec![
            running.clone(),
            cancelling.clone(),
            cancelling.clone(),
            terminal.clone(),
        ]
        .into_iter();
        let mut out = Vec::new();
        watch(
            || views.next().context("read past the end"),
            Duration::ZERO,
            true,
            &mut out,
        )
        .unwrap();
        let printed: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(printed, vec![running, cancelling, terminal]);
    }

    #[test]
    fn a_refused_watch_prints_the_refusal_under_json() {
        let id = mission_id_for(KEY).unwrap();
        let missing = serde_json::to_vec(&json!({ "ok": false, "accepted": false, "action": GET_ACTION, "status": "rejected", "error": { "code": "NOT_FOUND" } })).unwrap();
        let mut reads = vec![
            Ok(view(1, "queued", false)),
            view_answer(404, &missing, &id),
        ]
        .into_iter();
        let mut out = Vec::new();
        let error = watch(
            || reads.next().context("read past the end")?,
            Duration::ZERO,
            true,
            &mut out,
        )
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<MissionsExit>().map(|exit| exit.0),
            Some(1)
        );
        let lines: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec![
                view(1, "queued", false),
                json!({ "missionId": id, "error": { "code": "NOT_FOUND" } }),
            ]
        );
    }

    #[test]
    fn oversized_or_non_object_payloads_are_refused_before_sending() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.json");
        std::fs::write(&big, format!("{{\"task\":\"{}\"}}", "x".repeat(70_000))).unwrap();
        assert!(read_payload(&big).is_err());
        let array = dir.path().join("array.json");
        std::fs::write(&array, "[1]").unwrap();
        assert!(read_payload(&array).is_err());
        let good = dir.path().join("good.json");
        std::fs::write(&good, serde_json::to_vec(&payload()).unwrap()).unwrap();
        assert_eq!(read_payload(&good).unwrap(), payload());
    }
}
