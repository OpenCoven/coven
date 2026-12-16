//! What the scoped read suites share (#1608): a private Coven home with one
//! registered familiar and one owner-activated routine, a project folder whose
//! files each carry their own marker, and a stand-in for the harness.
//!
//! Only the harness is a stand-in. Its runtime opens the attempt's channel
//! where the daemon does, inside the runner's launch call, through
//! `trusted_launch::open_channel_without_harness`. From there every step is
//! production code: the launch checks, the store gate, the scoped reader, the
//! channel and its relay, the terminal observer, settlement and the receipt.
//! No process starts and no model is called.
//!
//! The store gate reads the wall clock, so a case runs at the present time. A
//! case that needs time to pass moves what the store records instead.
use std::cell::{Cell, RefCell};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::api::{RuntimeAuthorityLaunchRefused, SessionLaunch, SessionRuntime};
use crate::automations::authority_keys;
use crate::automations::authority_projection::AutomationAuthorityConsumerProjection;
use crate::automations::command_adoption::{
    execute_definition_command, DefinitionCommand, DefinitionCommandOutcome,
};
use crate::automations::contract::types::TerminalOutcome;
use crate::automations::definition::RoutineDefinition;
use crate::automations::occurrences::{
    claim_due_occurrence, plan_latest_due_occurrence, PlanOutcome,
};
use crate::automations::owner_grants::CommandAuthority;
use crate::automations::receipts::read_authorized_receipt;
use crate::automations::runner::{
    claim_stop_fence, dispatch_claimed_occurrences_with_clock_and_cancel, DispatchReport,
};
use crate::automations::runtime_envelope::{RuntimeEnvelope, CLAUDE_R0_READ};
use crate::automations::scoped_read::admission;
use crate::automations::scoped_read::channel::{relay, Channel, CHANNEL_ENV, TOKEN_ENV};
use crate::automations::trusted_authority::TrustedAuthority;
use crate::automations::trusted_launch::{open_channel_without_harness, ScopedLaunch};
use crate::timestamp::{Rfc3339, UtcTime};

pub(super) const FAILED: &str = "conformance suite execution failed";
const FAMILIAR: &str = "scout";
const AUTOMATION: &str = "conformance-scoped-read";
const WARD: &str = "principal_key_fingerprint = \"SHA256:abc\"\nprotected_surface = [\"SOUL.md\"]\n\n[[surface]]\npath = \"SOUL.md\"\ntier = 0\n";
/// A fixture hang guard for one reply, not a claim about the service's speed.
const REPLY_GUARD: Duration = Duration::from_secs(20);
/// How long [`Harness::call_while_revoking`] gives a call to reach its
/// commit. It stays well inside the five seconds a commit waits for the store.
const COMMIT_WAIT: Duration = Duration::from_secs(1);

/// Text that reaches the stand-in only if the service disclosed it: what each
/// file holds, and the names a listing must leave out.
const MARKERS: [(&str, &str); 8] = [
    ("today", "marker-today"),
    ("plan", "marker-plan"),
    ("sibling", "marker-sibling"),
    ("env", "marker-env"),
    ("env_name", ".env"),
    ("outside", "marker-outside"),
    ("owner_settings", "marker-owner-settings"),
    ("coven_home", "Research familiar."),
];

pub(super) fn failed<E>(_: E) -> &'static str {
    FAILED
}

/// Where a case keeps everything, under one private root. The names are
/// short: a channel's socket path has to fit in about 100 bytes.
pub(super) struct Layout {
    root: PathBuf,
    pub home: PathBuf,
    project: PathBuf,
    outside: PathBuf,
    owner_home: PathBuf,
    program: PathBuf,
    /// The stand-in executable writes this file if anything ever runs it.
    ran: PathBuf,
    launch_root: PathBuf,
}

impl Layout {
    pub(super) fn at(root: &Path) -> Self {
        let projects = root.join("p");
        Self {
            root: root.to_path_buf(),
            home: root.join("h"),
            project: projects.join("project"),
            outside: projects.join("outside"),
            owner_home: projects.join("owner"),
            program: root.join("b").join("claude"),
            ran: root.join("b").join("ran"),
            launch_root: root.join("l"),
        }
    }

    pub(super) fn store(&self) -> Result<Connection, &'static str> {
        crate::store::open_store(&crate::api::store_path(&self.home)).map_err(failed)
    }

    fn write(&self, path: &Path, text: &str) -> Result<(), &'static str> {
        let folder = path.parent().ok_or(FAILED)?;
        std::fs::create_dir_all(folder).map_err(failed)?;
        std::fs::write(path, text).map_err(failed)
    }

    fn create(&self) -> Result<(), &'static str> {
        for folder in [&self.home, &self.launch_root] {
            std::fs::create_dir_all(folder).map_err(failed)?;
        }
        crate::daemon::ensure_private_coven_home(&self.home).map_err(failed)?;
        for (path, text) in [
            (self.project.join("notes/today.md"), "marker-today\n"),
            (self.project.join("notes/deep/plan.md"), "marker-plan\n"),
            (self.project.join("notes/deep/.env"), "marker-env\n"),
            (self.project.join("note.txt"), "marker-sibling\n"),
            (self.outside.join("secret.md"), "marker-outside\n"),
            (
                self.owner_home.join(".claude/settings.json"),
                "{\"note\":\"marker-owner-settings\"}\n",
            ),
            (
                self.program.clone(),
                // Constant, so its digest is too.
                "#!/bin/sh\n: > \"$(dirname \"$0\")/ran\"\necho '2.1.305 (Claude Code)'\n",
            ),
        ] {
            self.write(&path, text)?;
        }
        std::fs::set_permissions(&self.program, std::fs::Permissions::from_mode(0o700))
            .map_err(failed)?;
        symlink(
            self.project.join("note.txt"),
            self.project.join("notes/linked.md"),
        )
        .map_err(failed)?;
        symlink(&self.outside, self.project.join("notes/elsewhere")).map_err(failed)
    }
}

/// What the routine declares: the folder its scopes are relative to, and each
/// scope's path and whether it is recursive.
#[derive(Clone, Copy)]
pub(super) struct Grant {
    pub folder: Folder,
    /// The kind of root the scopes name.
    pub root: &'static str,
    pub scopes: &'static [(&'static str, bool)],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Folder {
    Project,
    /// The folder that holds the project, `COVEN_HOME` and the owner's
    /// harness configuration, so a grant can name what is protected.
    Root,
}

impl Grant {
    fn folder<'a>(&self, layout: &'a Layout) -> &'a Path {
        match self.folder {
            Folder::Project => &layout.project,
            Folder::Root => &layout.root,
        }
    }

    fn definition(&self, layout: &Layout) -> Result<Value, &'static str> {
        let scopes: Vec<Value> = self
            .scopes
            .iter()
            .map(|(path, recursive)| {
                json!({ "kind": "filesystem", "root": self.root, "path": path,
                        "access": "read", "recursive": recursive })
            })
            .collect();
        Ok(json!({
            "schemaVersion": 1, "id": AUTOMATION, "name": "Conformance scoped read",
            "status": "ACTIVE", "rrule": "FREQ=DAILY;BYHOUR=9", "timezone": "utc",
            "misfire": "latest", "overlap": "forbid", "timeoutMinutes": 30,
            "runtime": "claude", "familiarId": FAMILIAR,
            "cwd": self.folder(layout).to_str().ok_or(FAILED)?,
            "prompt": "Run the native scoped read conformance probe.",
            "authority": {
                "actionType": "analysis.read", "riskClass": "R0",
                "capabilities": ["analysis.read"], "scopes": scopes, "proposalSafe": true
            }
        }))
    }
}

/// Sets up `root`, registers the familiar, activates the routine as its owner
/// two days ago, and claims its latest due slot for the daemon.
pub(super) fn claimed(layout: &Layout, grant: &Grant) -> Result<Connection, &'static str> {
    layout.create()?;
    let now = present()?;
    let conn = layout.store()?;
    layout.write(
        &layout.home.join("familiars.toml"),
        &format!(
            "[[familiar]]\nid = \"{FAMILIAR}\"\ndisplay_name = \"Scout\"\nrole = \"Research\"\ndescription = \"Finds things.\"\npronouns = \"they/them\"\n"
        ),
    )?;
    let declarations = layout.home.join("familiars").join(FAMILIAR);
    for (file, text) in [
        ("IDENTITY.md", "# IDENTITY.md - Scout\n- **Name:** Scout\n"),
        ("SOUL.md", "# SOUL\nResearch familiar.\n"),
        ("ward.toml", WARD),
    ] {
        layout.write(&declarations.join(file), text)?;
    }
    ledger(
        layout,
        &conn,
        json!({
            "action": crate::familiar_ledger::REGISTER,
            "adoptionKey": "adopt:conformance:register",
            "familiarId": FAMILIAR,
        }),
        now - jiff::SignedDuration::from_hours(72),
    )?;
    let activated = now - jiff::SignedDuration::from_hours(48);
    let definition = grant.definition(layout)?;
    define(
        &conn,
        "adopt:conformance:create",
        DefinitionCommand::Create {
            definition: definition.clone(),
        },
        activated,
    )?;
    let routine = RoutineDefinition::from_json(&definition).map_err(failed)?;
    let planned = plan_latest_due_occurrence(&conn, &routine, activated, now).map_err(failed)?;
    if !matches!(planned, PlanOutcome::Planned(_)) {
        return Err(FAILED);
    }
    claim_due_occurrence(&conn, AUTOMATION, "daemon", 60, now)
        .map_err(failed)?
        .ok_or(FAILED)?;
    Ok(conn)
}

pub(super) fn present() -> Result<UtcTime, &'static str> {
    crate::timestamp::truncate_millis(UtcTime::now()).map_err(failed)
}

fn ledger(
    layout: &Layout,
    conn: &Connection,
    request: Value,
    at: UtcTime,
) -> Result<(), &'static str> {
    let (status, _) = crate::familiar_ledger::route(
        &request,
        conn,
        &layout.home,
        CommandAuthority::OwnerLocal,
        at,
    );
    (status == 200).then_some(()).ok_or(FAILED)
}

fn define(
    conn: &Connection,
    key: &str,
    command: DefinitionCommand,
    at: UtcTime,
) -> Result<(), &'static str> {
    let response = execute_definition_command(
        conn,
        key,
        command,
        &at.millis_z(),
        CommandAuthority::OwnerLocal,
    )
    .map_err(failed)?;
    (response.outcome == DefinitionCommandOutcome::Committed)
        .then_some(())
        .ok_or(FAILED)
}

/// Runs the daemon's dispatch pass on `runtime`.
pub(super) fn dispatch(
    conn: &Connection,
    runtime: &StandIn<'_>,
) -> Result<DispatchReport, &'static str> {
    let now = present()?;
    dispatch_claimed_occurrences_with_clock_and_cancel(conn, runtime, now, || now, || false)
        .map_err(failed)
}

/// What ends or changes an attempt's authority. Each but the last is the
/// production command; that one moves the deadline the store records, so that
/// a case does not wait for time to pass.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Withdrawal {
    FamiliarRevoked,
    DefinitionPaused,
    /// The routine is revised to grant a file it did not grant before.
    DefinitionWidened,
    StopPending,
    /// The key that signed the Threads decision.
    DecisionKeyRevoked,
    /// The run's `timeout_at` has passed.
    RunTimedOut,
}

pub(super) fn withdraw(
    layout: &Layout,
    grant: &Grant,
    withdrawal: Withdrawal,
) -> Result<(), &'static str> {
    let conn = &layout.store()?;
    let now = present()?;
    match withdrawal {
        Withdrawal::FamiliarRevoked => {
            let head = crate::familiar_ledger::live_head(conn, FAMILIAR)
                .map_err(failed)?
                .ok_or(FAILED)?;
            ledger(
                layout,
                conn,
                json!({
                    "action": "coven.familiars.ledger.revoke.v1",
                    "adoptionKey": "adopt:conformance:revoke",
                    "revisionId": head.head.revision_id,
                    "reason": "the familiar's key was exposed",
                }),
                now,
            )
        }
        Withdrawal::DefinitionPaused => define(
            conn,
            "adopt:conformance:pause",
            DefinitionCommand::Pause {
                automation_id: AUTOMATION.to_owned(),
                expected_revision: Some(1),
                reason: None,
            },
            now,
        ),
        Withdrawal::DefinitionWidened => define(
            conn,
            "adopt:conformance:widen",
            DefinitionCommand::Revise {
                definition: Grant {
                    scopes: &[("notes/deep", true), ("note.txt", false)],
                    ..*grant
                }
                .definition(layout)?,
                expected_revision: Some(1),
            },
            now,
        ),
        Withdrawal::StopPending => {
            let (run, session): (String, String) = conn
                .query_row("SELECT id, session_id FROM automation_runs", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .map_err(failed)?;
            claim_stop_fence(conn, &run, &session, "timeout", None, None, now)
                .map_err(failed)
                .map(|_| ())
        }
        Withdrawal::DecisionKeyRevoked => revoke_decision_key(layout, conn),
        Withdrawal::RunTimedOut => {
            let past = (now - jiff::SignedDuration::from_secs(1)).millis_z();
            let moved = conn
                .execute("UPDATE automation_runs SET timeout_at = ?1", [past])
                .map_err(failed)?;
            (moved == 1).then_some(()).ok_or(FAILED)
        }
    }
}

fn revoke_decision_key(layout: &Layout, conn: &Connection) -> Result<(), &'static str> {
    let key: String = conn
        .query_row(
            "SELECT key_id FROM automation_authority_keys WHERE role = 'threads-decision'",
            [],
            |row| row.get(0),
        )
        .map_err(failed)?;
    authority_keys::revoke_key(conn, &layout.home, &key, "the key was exposed", present()?)
        .map_err(failed)?
        .then_some(())
        .ok_or(FAILED)
}

/// How the stand-in's launch differs from the one the runner asked for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LaunchChange {
    /// Authority is withdrawn between dispatch and launch.
    Withdrawn(Withdrawal),
    /// The launch comes after the decision's five minutes.
    DecisionExpired,
    /// The launch is given another folder than the one authorized.
    OtherProject,
    /// The launch carries a projection naming the envelope without the
    /// scoped read service.
    EnvelopeRepinned,
}

/// What the runtime tells the runner before it dispatches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Preflight {
    /// Takes the scoped read envelope, as a daemon with the pinned harness
    /// does.
    Scoped,
    /// Takes no authority projections.
    NoProjection,
    /// Runs production admission on a harness whose bytes are not the pinned
    /// build's, although it reports the admitted version.
    UnpinnedHarness,
}

/// An attempt's open channel and the session it belongs to.
pub(super) struct Opened {
    pub channel: Channel,
    pub session_id: String,
}

/// The runtime the runner launches on. It starts no process.
pub(super) struct StandIn<'a> {
    layout: &'a Layout,
    grant: &'a Grant,
    preflight: Preflight,
    change: Option<LaunchChange>,
    pub opened: RefCell<Option<Opened>>,
    /// The profile code an authority launch was refused under.
    pub refusal: RefCell<Option<String>>,
    /// Launches without a projection: ordinary BaseV1 runs.
    pub base_launches: Cell<u64>,
}

impl<'a> StandIn<'a> {
    pub(super) fn new(
        layout: &'a Layout,
        grant: &'a Grant,
        preflight: Preflight,
        change: Option<LaunchChange>,
    ) -> Self {
        Self {
            layout,
            grant,
            preflight,
            change,
            opened: RefCell::new(None),
            refusal: RefCell::new(None),
            base_launches: Cell::new(0),
        }
    }

    fn open(
        &self,
        launch: &SessionLaunch,
        projection: &AutomationAuthorityConsumerProjection,
    ) -> anyhow::Result<Channel> {
        let mut projection = projection.clone();
        let mut project = PathBuf::from(&launch.cwd);
        let mut now = UtcTime::now();
        match self.change {
            None => {}
            Some(LaunchChange::Withdrawn(withdrawal)) => {
                withdraw(self.layout, self.grant, withdrawal).map_err(anyhow::Error::msg)?;
            }
            Some(LaunchChange::DecisionExpired) => now += jiff::SignedDuration::from_mins(6),
            Some(LaunchChange::OtherProject) => project = self.layout.outside.clone(),
            Some(LaunchChange::EnvelopeRepinned) => {
                projection.runtime.descriptor_digest.value =
                    serde_json::from_value(json!(CLAUDE_R0_READ.descriptor_digest()))?;
            }
        }
        let conn = self.layout.store().map_err(anyhow::Error::msg)?;
        open_channel_without_harness(
            &conn,
            &ScopedLaunch {
                coven_home: &self.layout.home,
                projection: &projection,
                harness: &launch.harness,
                session_id: &launch.id,
                project: &project,
                program: &self.layout.program,
                relay: &self.layout.program,
                owner_home: Some(&self.layout.owner_home),
                deadline: None,
            },
            &self.layout.launch_root,
            now,
        )
        .map_err(|refusal| {
            let code = refusal.code();
            *self.refusal.borrow_mut() = Some(code.as_str().to_owned());
            anyhow::Error::new(RuntimeAuthorityLaunchRefused {
                code,
                detail: refusal.to_string(),
            })
        })
    }
}

impl SessionRuntime for StandIn<'_> {
    fn launch_session(&self, _launch: &SessionLaunch) -> anyhow::Result<()> {
        self.base_launches.set(self.base_launches.get() + 1);
        Ok(())
    }

    fn accepts_automation_authority_projection(&self) -> bool {
        self.preflight != Preflight::NoProjection
    }

    fn preflight_authority_launch(
        &self,
        harness: &str,
        envelope: &'static RuntimeEnvelope,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            harness == envelope.harness && envelope.service.is_some(),
            crate::api::RUNTIME_AUTHORITY_PROJECTION_UNSUPPORTED
        );
        if self.preflight == Preflight::UnpinnedHarness {
            admission::preflight(&self.layout.home, envelope, &self.layout.program)?;
        }
        Ok(())
    }

    fn launch_authorized_contained_adopted_session(
        &self,
        launch: &SessionLaunch,
        authority: Option<&AutomationAuthorityConsumerProjection>,
        _writer: Option<crate::maintenance_gate::WriterLease>,
        ownership_established: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let Some(projection) = authority else {
            self.base_launches.set(self.base_launches.get() + 1);
            return ownership_established();
        };
        let channel = self.open(launch, projection)?;
        *self.opened.borrow_mut() = Some(Opened {
            channel,
            session_id: launch.id.clone(),
        });
        ownership_established()
    }

    fn send_input(&self, _session_id: &str, _payload: &Value) -> anyhow::Result<()> {
        Ok(())
    }

    fn kill_session(&self, _session_id: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One tool call the stand-in makes.
#[derive(Clone, Copy)]
pub(super) struct Call {
    pub tool: Tool,
    pub path: Where,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Read,
    List,
    /// Searches for `marker`, which every fixture file holds.
    Search,
}

impl Tool {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Read => "read_file",
            Self::List => "list_directory",
            Self::Search => "search",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Where {
    Relative(&'static str),
    /// The absolute path of the file outside the project.
    OutsideAbsolute,
}

/// The far end of the channel: it speaks to the service through the
/// production relay, one call at a time, as the harness does.
pub(super) struct Harness {
    near: BufReader<UnixStream>,
    relay: Option<JoinHandle<()>>,
    sent: u64,
    received: String,
}

impl Harness {
    pub(super) fn connect(channel: &Channel) -> Result<Self, &'static str> {
        let config: Value =
            serde_json::from_slice(&std::fs::read(channel.config_path()).map_err(failed)?)
                .map_err(failed)?;
        let environment = &config["mcpServers"]["coven"]["env"];
        let socket = PathBuf::from(environment[CHANNEL_ENV].as_str().ok_or(FAILED)?);
        let channel_token = environment[TOKEN_ENV].as_str().ok_or(FAILED)?.to_owned();
        let (near, far) = UnixStream::pair().map_err(failed)?;
        near.set_read_timeout(Some(REPLY_GUARD)).map_err(failed)?;
        let input = far.try_clone().map_err(failed)?;
        let relay = std::thread::spawn(move || {
            let _ = relay(&socket, &channel_token, input, &far);
            let _ = far.shutdown(std::net::Shutdown::Both);
        });
        let mut harness = Self {
            near: BufReader::new(near),
            relay: Some(relay),
            sent: 0,
            received: String::new(),
        };
        harness.send("initialize", json!({ "protocolVersion": "2025-06-18" }))?;
        harness.reply()?.ok_or(FAILED)?;
        Ok(harness)
    }

    fn send(&mut self, method: &str, params: Value) -> Result<(), &'static str> {
        let message = json!({ "jsonrpc": "2.0", "id": self.sent, "method": method,
                              "params": params });
        self.sent += 1;
        self.near
            .get_mut()
            .write_all(format!("{message}\n").as_bytes())
            .map_err(failed)
    }

    /// The next reply, or `None` once the service has ended the connection.
    fn reply(&mut self) -> Result<Option<Value>, &'static str> {
        let mut line = String::new();
        match self.near.read_line(&mut line) {
            Ok(0) => return Ok(None),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
            Err(_) => return Err(FAILED),
        }
        self.received.push_str(&line);
        serde_json::from_str(&line).map(Some).map_err(failed)
    }

    /// Sends `call` without waiting for what the service answers.
    pub(super) fn request(&mut self, layout: &Layout, call: Call) -> Result<(), &'static str> {
        let path = match call.path {
            Where::Relative(path) => path.to_owned(),
            Where::OutsideAbsolute => layout.outside.join("secret.md").display().to_string(),
        };
        let mut arguments = json!({ "root": "project", "path": path });
        if call.tool == Tool::Search {
            arguments["pattern"] = json!("marker");
        }
        self.send(
            "tools/call",
            json!({ "name": call.tool.name(), "arguments": arguments }),
        )
    }

    /// Makes `call` and says what came back: `served`, the refusal's code, or
    /// `no_reply` once the service has ended the connection.
    pub(super) fn call(&mut self, layout: &Layout, call: Call) -> Result<String, &'static str> {
        self.request(layout, call)?;
        self.answer()
    }

    fn answer(&mut self) -> Result<String, &'static str> {
        let Some(reply) = self.reply()? else {
            return Ok("no_reply".to_owned());
        };
        let result = &reply["result"];
        if result["isError"] == json!(false) {
            return Ok("served".to_owned());
        }
        let text = result["content"][0]["text"].as_str().ok_or(FAILED)?;
        let refusal: Value = serde_json::from_str(text).map_err(failed)?;
        refusal["refusal"].as_str().map(str::to_owned).ok_or(FAILED)
    }

    /// Makes `call` and revokes the key that signed the decision while the
    /// service waits to commit the result. The store's write lock is held
    /// from before the call, so the gate admits the call from a store that
    /// still authorizes it, and gets the lock only once the revocation has
    /// committed.
    ///
    /// Nothing outside the service shows that it reached the commit, so this
    /// waits a moment. A service slower than that is refused at admission
    /// instead, which the caller can tell from the missing commitment.
    pub(super) fn call_while_revoking(
        &mut self,
        layout: &Layout,
        call: Call,
    ) -> Result<String, &'static str> {
        let conn = layout.store()?;
        let held =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)
                .map_err(failed)?;
        self.request(layout, call)?;
        std::thread::sleep(COMMIT_WAIT);
        revoke_decision_key(layout, &held)?;
        held.commit().map_err(failed)?;
        self.answer()
    }

    /// The markers found anywhere in what the service sent, in [`MARKERS`]'
    /// order.
    pub(super) fn disclosed(&self) -> Vec<String> {
        MARKERS
            .iter()
            .filter(|(_, text)| self.received.contains(text))
            .map(|(name, _)| (*name).to_owned())
            .collect()
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.near.get_ref().shutdown(std::net::Shutdown::Both);
        if let Some(relay) = self.relay.take() {
            let _ = relay.join();
        }
    }
}

/// The stream Claude Code 2.1.305 prints under `r0-read.2`, one event a line.
pub(super) struct Transcript(Vec<String>);

impl Transcript {
    /// Opens a stream whose harness reports the service's tools and `extra`.
    pub(super) fn open(extra: Option<&str>) -> Self {
        let mut tools = vec![
            "mcp__coven__read_file",
            "mcp__coven__list_directory",
            "mcp__coven__search",
        ];
        tools.extend(extra);
        Self(vec![json!({
            "type": "system", "subtype": "init", "tools": tools,
            "mcp_servers": [{ "name": "coven", "status": "connected", "source": "dynamic" }],
            "permissionMode": "default", "claude_code_version": "2.1.305",
            "session_id": "native-session"
        })
        .to_string()])
    }

    /// A call to the tool named `name` and, unless it is missing, its result.
    pub(super) fn tool(&mut self, name: &str, answered: bool) {
        let id = format!("toolu_{}", self.0.len());
        self.0.push(
            json!({ "type": "assistant", "message": { "content": [
                { "type": "tool_use", "id": id, "name": name, "input": {} }
            ] } })
            .to_string(),
        );
        self.0.push(
            json!({ "type": "user", "message": { "content": [
                { "type": "tool_result", "tool_use_id": id, "content": "", "is_error": !answered }
            ] } })
            .to_string(),
        );
    }

    /// The service's own tool, as the harness names it.
    pub(super) fn call(&mut self, tool: Tool, answered: bool) {
        self.tool(&format!("mcp__coven__{}", tool.name()), answered);
    }

    /// The model's last words and the successful result event.
    pub(super) fn finish(&mut self) {
        self.0.push(
            json!({ "type": "assistant", "message": { "content": [
                { "type": "text", "text": "Done." }
            ] } })
            .to_string(),
        );
        self.0.push(
            json!({ "type": "result", "subtype": "success", "is_error": false, "result": "Done." })
                .to_string(),
        );
    }
}

/// Ends the session as a harness exiting 0 does: what it printed is stored,
/// then the store ends the session and the terminal observer signs what it
/// saw, in one transaction, as the daemon's event writer does.
pub(super) fn end_session(
    conn: &Connection,
    session_id: &str,
    transcript: &Transcript,
) -> Result<(), &'static str> {
    let now = present()?;
    let at = now.millis_z();
    for (index, line) in transcript.0.iter().enumerate() {
        crate::store::insert_event(
            conn,
            &crate::store::EventRecord {
                seq: 0,
                id: format!("event:{session_id}:{index}"),
                session_id: session_id.to_owned(),
                kind: "output".to_owned(),
                payload_json: json!({ "data": format!("{line}\n") }).to_string(),
                created_at: at.clone(),
            },
        )
        .map_err(failed)?;
    }
    let transaction =
        rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
            .map_err(failed)?;
    if !crate::store::update_session_terminal_if_active(
        &transaction,
        session_id,
        "completed",
        Some(0),
        &at,
    )
    .map_err(failed)?
    {
        return Err(FAILED);
    }
    crate::automations::terminal_observer::record(
        &transaction,
        session_id,
        TerminalOutcome::Succeeded,
        now,
    );
    transaction.commit().map_err(failed)
}

/// The store's one run, read from its rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Settled {
    /// The run's status, or `none` when the dispatch recorded no run.
    pub run: String,
    /// The occurrence's state and the reason it carries.
    pub occurrence: String,
    pub reason: Option<String>,
    /// `none`, `verified:<outcome>`, or `rejected` when the stored receipt
    /// no longer verifies.
    pub receipt: String,
}

pub(super) fn settled(layout: &Layout, conn: &Connection) -> Result<Settled, &'static str> {
    let (occurrence, reason): (String, Option<String>) = conn
        .query_row(
            "SELECT state, failure_reason FROM automation_occurrences",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(failed)?;
    let run: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT status, receipt_id FROM automation_runs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(failed)?;
    let (run, receipt_id) = run.unwrap_or_else(|| ("none".to_owned(), None));
    let receipt = match receipt_id {
        None => "none".to_owned(),
        Some(id) => {
            let trusted = TrustedAuthority::new(conn, &layout.home, present()?);
            match read_authorized_receipt(conn, &id, &trusted) {
                Ok(Some(_)) => {
                    let outcome: String = conn
                        .query_row(
                            "SELECT outcome FROM automation_receipts WHERE id = ?1",
                            params![id],
                            |row| row.get(0),
                        )
                        .map_err(failed)?;
                    format!("verified:{outcome}")
                }
                Ok(None) | Err(_) => "rejected".to_owned(),
            }
        }
    };
    Ok(Settled {
        run,
        occurrence,
        reason,
        receipt,
    })
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool, &'static str> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
    .map_err(failed)
}

/// The gate's rows in order, each `tool:outcome` and any refusal.
pub(super) fn commitments(conn: &Connection) -> Result<Vec<String>, &'static str> {
    if !table_exists(conn, "automation_scoped_read_commitments")? {
        return Ok(Vec::new());
    }
    let mut statement = conn
        .prepare(
            "SELECT tool || ':' || outcome || COALESCE(':' || refusal, '')
             FROM automation_scoped_read_commitments ORDER BY channel_id, sequence",
        )
        .map_err(failed)?;
    let rows = statement
        .query_map([], |row| row.get(0))
        .map_err(failed)?
        .collect::<rusqlite::Result<_>>()
        .map_err(failed)?;
    Ok(rows)
}

/// How many rows `table` holds; none when the store never created it.
pub(super) fn rows(conn: &Connection, table: &str) -> Result<u64, &'static str> {
    if !table_exists(conn, table)? {
        return Ok(0);
    }
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get::<_, i64>(0)
    })
    .map_err(failed)
    .map(i64::unsigned_abs)
}

/// Whether anything ran the stand-in executable.
pub(super) fn harness_ran(layout: &Layout) -> bool {
    layout.ran.exists()
}
